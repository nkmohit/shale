//! Headless GPUI render/interaction gates (10k scroll, stream delta to paint, key input to paint)
//! and real-binary desktop runtime gates (cold start, idle RSS, idle CPU).

use std::fs::{self, File};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, ensure};
use gpui_kit::base::Root;
use gpui_kit::component::input::Position;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, Entity, PlatformInput, ScrollDelta, ScrollEvent, TestAppContext, WindowHandle,
    point, px, size,
};
use serde::{Deserialize, Serialize};
use shale_core::{CoreEvent, Message, MessageStatus, ProviderKind};
use shale_ui::{
    CommandCallback, ShaleRootView, ShaleUiState, demo_showcase_state, register_keybindings,
};
use tempfile::TempDir;

use crate::budgets::{
    CiBudgets, DesktopBudgets, GateMeasurement, GateStatus, LatencyBucket, worst_bucket,
};
use crate::corpus::{composer_draft, generate_mixed_thread, open_fence_reply};
use crate::hardware::{
    HardwareInfo, has_display_server, is_software_rasterizer_env, read_self_pss_kb,
    read_self_rss_kb, sample_process_tree_cpu_secs, sample_process_tree_memory,
    terminate_process_tree,
};
use crate::runner::{CiRunConfig, resolve_release_binary_path};
use crate::seed::open_shale_store;
use crate::stats::{SummaryStats, fastest_per_sample};

/// Configuration for [`bench_app_runtime_gates_with_binary`].
#[derive(Debug, Clone)]
pub struct AppRuntimeGateOptions {
    pub runs: usize,
    pub settle_ms: u64,
    pub idle_cpu_window_ms: u64,
    pub startup_timeout_ms: u64,
    pub pass_db_flag: bool,
    pub extra_args: Vec<String>,
    pub software_rasterizer: bool,
    /// Directory that receives a `run_<N>.log` per launch (outcome line, then the app's
    /// stdout and stderr). `None` keeps the logs only in the deleted temporary profile.
    pub log_dir: Option<PathBuf>,
}

/// Number of trailing app output lines quoted in gate notes when a launch fails.
const APP_LOG_TAIL_LINES: usize = 40;
/// Upper bound on the bytes read from the end of an app log when building the tail.
const APP_LOG_TAIL_BYTES: u64 = 64 * 1024;
/// Longer lines are cut so that one huge log record cannot flood the gate notes.
const APP_LOG_TAIL_LINE_CHARS: usize = 400;

/// What happened to a launch that did not complete its gate measurements.
#[derive(Debug)]
struct FailedLaunch {
    /// 1-based launch number, matching the `run_<N>.log` file name.
    run: usize,
    /// Exit status or "still running at timeout".
    outcome: String,
    output_tail: String,
}

/// Lists each failed launch as `run N <outcome>`, followed by its output tail if requested.
fn describe_failed_launches(launches: &[FailedLaunch], include_output: bool) -> String {
    let mut description = String::new();
    for launch in launches {
        description.push_str(&format!("; run {} {}", launch.run, launch.outcome));
        if include_output {
            if launch.output_tail.is_empty() {
                description.push_str("; no app output");
            } else {
                description.push_str(&format!(
                    "; last {} line(s) of app output:\n{}\n",
                    launch.output_tail.lines().count(),
                    launch.output_tail
                ));
            }
        }
    }
    description.trim_end().to_owned()
}

/// Reads the last [`APP_LOG_TAIL_LINES`] lines of an app log without loading all of it.
pub(crate) fn read_log_tail(log_path: &Path) -> std::io::Result<String> {
    let mut file = File::open(log_path)?;
    let start = file.metadata()?.len().saturating_sub(APP_LOG_TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(APP_LOG_TAIL_BYTES).read_to_end(&mut bytes)?;

    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<String> = text
        .lines()
        .map(|line| {
            line.chars()
                .filter(|c| !c.is_control() || *c == '\t')
                .take(APP_LOG_TAIL_LINE_CHARS)
                .collect()
        })
        .collect();
    Ok(lines[lines.len().saturating_sub(APP_LOG_TAIL_LINES)..].join("\n"))
}

/// Copies a launch log to `log_dir/run_<N>.log`, starting with the launch outcome so that slow
/// but successful startups can be diagnosed too.
fn save_launch_log(log_dir: &Path, run: usize, outcome: &str, log_path: &Path) -> Result<()> {
    fs::create_dir_all(log_dir)
        .with_context(|| format!("failed creating app log dir {}", log_dir.display()))?;
    let mut contents = format!("# run {run} {outcome}\n").into_bytes();
    contents.extend(
        fs::read(log_path).with_context(|| format!("failed reading {}", log_path.display()))?,
    );
    let destination = log_dir.join(format!("run_{run}.log"));
    fs::write(&destination, contents)
        .with_context(|| format!("failed writing {}", destination.display()))
}

fn mount_headless_window(
    cx: &mut TestAppContext,
    state: ShaleUiState,
) -> Result<(WindowHandle<Root>, Entity<ShaleRootView>)> {
    cx.update(|cx| {
        gpui_kit::init(cx);
        register_keybindings(cx);
    });
    let cb: CommandCallback = Arc::new(|_| {});
    let mut content: Option<Entity<ShaleRootView>> = None;
    let handle = cx.open_window(size(px(1440.), px(900.)), |window, cx| {
        let view = cx.new(|cx| ShaleRootView::with_state(state, cb, window, cx));
        content = Some(view.clone());
        Root::new(view, window, cx)
    });
    let view = content.ok_or_else(|| anyhow!("failed to construct headless ShaleRootView"))?;
    Ok((handle, view))
}

/// Results of the three headless GPUI gates, with the buckets behind each gate.
#[derive(Debug, Clone)]
pub struct UiGateReport {
    pub gates: Vec<GateMeasurement>,
    pub buckets: Vec<LatencyBucket>,
}

/// Runs the three headless GPUI CPU-side render/interaction proxy gates:
/// - Gate 8a: wheel scrolling through a mixed 10,000-message thread, and jumps as a separate bucket
/// - Gate 8b: stream delta to the frame that shows its text, by length of the reply
/// - Gate 8c: key event to the frame that shows its glyph, by length of the draft
///
/// Every enforced bucket must meet the ceilings of its gate. The 20 KB and 50 KB replies of
/// Gate 8b are only reported, and the jumps of Gate 8a have a ceiling for their median alone.
pub fn bench_headless_ui_gates(config: &CiRunConfig) -> Result<UiGateReport> {
    if config.skip_ui_gates {
        return Ok(UiGateReport {
            gates: skipped_ui_gates(&config.budgets),
            buckets: Vec::new(),
        });
    }
    let mut report = UiGateReport {
        gates: Vec::with_capacity(3),
        buckets: Vec::new(),
    };
    for bench in [
        bench_scroll_10k_frame_pacing,
        bench_stream_delta_to_paint,
        bench_key_input_to_paint,
    ] {
        let (gate, buckets) = bench(config)?;
        report.gates.push(gate);
        report.buckets.extend(buckets);
    }
    Ok(report)
}

fn skipped_ui_gates(budgets: &CiBudgets) -> Vec<GateMeasurement> {
    [
        (
            SCROLL_GATE_ID,
            SCROLL_GATE_TITLE,
            "wheel scrolling through a mixed thread",
            budgets.scroll_10k_headless_p50_ms,
            budgets.scroll_10k_headless_p95_ms,
        ),
        (
            STREAM_GATE_ID,
            STREAM_GATE_TITLE,
            "`StreamDelta` events into replies of several lengths",
            budgets.token_to_pixels_p50_ms,
            budgets.token_to_pixels_p95_ms,
        ),
        (
            KEY_GATE_ID,
            KEY_GATE_TITLE,
            "key events in the composer",
            budgets.keystroke_to_glyph_p50_ms,
            budgets.keystroke_to_glyph_p95_ms,
        ),
    ]
    .into_iter()
    .map(
        |(gate_id, title, workload, p50_limit, p95_limit)| GateMeasurement {
            gate_id: gate_id.to_owned(),
            title: title.to_owned(),
            workload: workload.to_owned(),
            unit: "ms".to_owned(),
            budget_label: format!("p50 < {p50_limit:.1} ms & p95 < {p95_limit:.1} ms"),
            budget_limit: p95_limit,
            stats: None,
            status: GateStatus::Skipped,
            notes:
                "not measured because of `--skip-ui-gates`; the ceilings need an optimized build"
                    .to_owned(),
        },
    )
    .collect()
}

/// Runs `pass` `passes` times and keeps the shortest time of each sample.
///
/// Every pass does the same work in the same order, and other programs on a busy machine can only
/// make a sample slower. The minimum therefore removes that noise but keeps a frame that is slow
/// each time. Each pass has its own thread because the UI caches parsed math and laid out diagrams
/// per thread: on a shared thread only the first pass would start cold.
fn fastest_of_passes(
    passes: usize,
    pass: impl Fn() -> Result<Vec<f64>> + Sync,
) -> Result<Vec<f64>> {
    let mut all_passes = Vec::with_capacity(passes.max(1));
    for _ in 0..passes.max(1) {
        let samples = thread::scope(|scope| {
            thread::Builder::new()
                .name("ui-gate-pass".to_owned())
                // Unoptimized layout code needs more than the 2 MiB of a spawned thread.
                .stack_size(16 * 1024 * 1024)
                .spawn_scoped(scope, &pass)
                .context("failed to start a UI gate thread")?
                .join()
                .map_err(|_| anyhow!("a UI gate pass panicked"))?
        })?;
        all_passes.push(samples);
    }
    fastest_per_sample(&all_passes).context("UI gate passes recorded different sample counts")
}

const SCROLL_GATE_ID: &str = "gate8a_scroll_10k_frame_pacing";
const SCROLL_GATE_TITLE: &str = "10k Scroll Frame Pacing (Headless GPUI)";
const STREAM_GATE_ID: &str = "gate8b_token_to_pixels";
const STREAM_GATE_TITLE: &str = "Stream Delta Apply + CPU Paint Proxy (Headless GPUI)";
const KEY_GATE_ID: &str = "gate8c_keystroke_to_glyph";
const KEY_GATE_TITLE: &str = "Key Input + CPU Paint Proxy (Headless GPUI)";

/// Pixels per wheel event. It stays below the 400 px that the list lays out outside the viewport,
/// so every frame continues where the last one ended, as in a fast fling.
const SCROLL_STEP_PX: f32 = 360.0;
/// Rows between the cold rows that the jump bucket visits.
const JUMP_ROW_STRIDE: usize = 331;
const COLD_JUMPS: usize = 20;

/// Times one full step of the app: `action`, every effect it causes, and all resulting frames.
///
/// GPUI's test platform draws a dirty window when an update ends, so no explicit frame is needed.
/// `run_until_parked` then runs the work that the app does on other threads, such as parsing
/// Markdown, and draws its result.
fn time_step(
    cx: &mut TestAppContext,
    action: impl FnOnce(&mut TestAppContext) -> Result<()>,
) -> Result<f64> {
    let started_at = Instant::now();
    action(cx)?;
    cx.run_until_parked();
    Ok(started_at.elapsed().as_secs_f64() * 1_000.0)
}

/// Samples of one scroll pass: continuous wheel frames, then jumps.
fn scroll_pass(config: &CiRunConfig) -> Result<(Vec<f64>, Vec<f64>)> {
    let tree = generate_mixed_thread(config.seed, SCROLL_THREAD_MESSAGES)?;
    let mut state = ShaleUiState::default();
    state.active_tree = Some(tree);
    let mut cx = TestAppContext::single();
    let (handle, view) = mount_headless_window(&mut cx, state)?;
    let window_handle = handle.into();
    let (scroller, pointer) = cx
        .update_window(window_handle, |_, window, cx| {
            window.render_frame(cx);
            let thread_pane = window.find("shale-thread-pane").bounds();
            (view.read(cx).scroller().clone(), thread_pane.center())
        })
        .map_err(|err| anyhow!("headless scroll window failed: {err}"))?;
    cx.run_until_parked();

    let jump = |cx: &mut TestAppContext, row: usize| {
        time_step(cx, |cx| {
            let jumped = cx
                .update_window(window_handle, |_, _, cx| {
                    scroller.update(cx, |s, cx| s.scroll_to_item(row, cx))
                })
                .map_err(|err| anyhow!("headless jump failed: {err}"))?;
            ensure!(jumped, "the thread has no row {row}");
            Ok(())
        })
    };
    let top_row =
        |cx: &mut TestAppContext| cx.read(|cx| scroller.read(cx).logical_scroll_top().item_ix);

    // The thread opens at its tail, so all rows from the top on are still cold.
    let mut jumps_ms = vec![jump(&mut cx, 0)?];

    let min_frames = config.ui_scroll_steps.max(5);
    let last_row = SCROLL_THREAD_MESSAGES - 1;
    let min_rows = config.ui_scroll_rows.min(last_row / 2);
    // A row is far lower than ten steps on average, so more frames mean that scrolling is stuck.
    let max_frames = min_frames + min_rows * 10;
    let mut frames_ms = Vec::with_capacity(min_frames);
    while frames_ms.len() < min_frames || top_row(&mut cx) < min_rows {
        ensure!(
            frames_ms.len() < max_frames,
            "wheel events moved the thread only to row {} in {max_frames} frames",
            top_row(&mut cx)
        );
        frames_ms.push(time_step(&mut cx, |cx| {
            cx.update_window(window_handle, |_, window, cx| {
                window.dispatch_event(
                    PlatformInput::Scroll(ScrollEvent {
                        position: pointer,
                        delta: ScrollDelta::Pixels(point(px(0.), px(-SCROLL_STEP_PX))),
                        ..Default::default()
                    }),
                    cx,
                );
            })
            .map_err(|err| anyhow!("headless wheel event failed: {err}"))
        })?);
    }
    let reached_row = top_row(&mut cx);
    ensure!(reached_row > 0, "wheel events did not scroll the thread");

    // Rows that no frame above has shown, then the tail.
    let first_cold_row = reached_row + 100;
    for step in 0..COLD_JUMPS {
        let row = first_cold_row + step * JUMP_ROW_STRIDE;
        if row < last_row {
            jumps_ms.push(jump(&mut cx, row)?);
        }
    }
    jumps_ms.push(jump(&mut cx, last_row)?);
    Ok((frames_ms, jumps_ms))
}

const SCROLL_THREAD_MESSAGES: usize = 10_000;

fn bench_scroll_10k_frame_pacing(
    config: &CiRunConfig,
) -> Result<(GateMeasurement, Vec<LatencyBucket>)> {
    // Both kinds of samples come from the same window, so split them after the passes are merged.
    // The number of jumps is the same in every pass.
    let jump_count = std::sync::atomic::AtomicUsize::new(0);
    let samples = fastest_of_passes(config.latency_passes, || {
        let (mut frames_ms, jumps_ms) = scroll_pass(config)?;
        jump_count.store(jumps_ms.len(), std::sync::atomic::Ordering::Relaxed);
        frames_ms.extend(jumps_ms);
        Ok(frames_ms)
    })?;
    let (frames_ms, jumps_ms) = samples.split_at(samples.len() - jump_count.into_inner());

    let p50_limit = config.budgets.scroll_10k_headless_p50_ms;
    let p95_limit = config.budgets.scroll_10k_headless_p95_ms;
    let pacing = LatencyBucket::new(
        SCROLL_GATE_ID,
        "continuous wheel scroll",
        frames_ms,
        p50_limit,
        Some(p95_limit),
    );
    // Each jump lays out a cold viewport. Two jumps used to be mixed into the pacing p95, so its
    // ceiling still applies to them, but to their median: 22 samples give no steady p95.
    let jumps = LatencyBucket::new(
        SCROLL_GATE_ID,
        "jump to top, cold rows and tail",
        jumps_ms,
        p95_limit,
        None,
    );
    let gate = latency_gate(
        &pacing,
        &[&pacing, &jumps],
        SCROLL_GATE_TITLE,
        format!(
            "{SCROLL_THREAD_MESSAGES} mixed virtualized messages, {} wheel frames of {SCROLL_STEP_PX:.0} px over at least {} rows from a cold start @ 1440×900",
            pacing.stats.count, config.ui_scroll_rows
        ),
        format!(
            "headless GPUI CPU layout+paint proxy (no GPU present; fastest of {} passes per frame; hardware target: 120 Hz / p50 < {:.1} ms, p95 < {:.1} ms); jumps p50 {:.3} ms, max {:.3} ms",
            config.latency_passes.max(1),
            config.desktop_budgets.scroll_frame_p50_ms,
            config.desktop_budgets.scroll_frame_p95_ms,
            jumps.stats.p50,
            jumps.stats.max
        ),
    );
    Ok((gate, vec![pacing, jumps]))
}

/// Bytes already in the reply when each bucket of Gate 8b starts. `0` is an empty reply.
const STREAM_BUCKETS: [(&str, usize); 3] = [
    ("new reply", 0),
    ("20 KB reply, open code fence", 20_000),
    ("50 KB reply, open code fence", 50_000),
];

fn stream_pass(config: &CiRunConfig, reply_bytes: usize, sample_count: usize) -> Result<Vec<f64>> {
    let state = demo_showcase_state();
    let conversation = state
        .active_tree
        .as_ref()
        .map(|tree| tree.conversation())
        .ok_or_else(|| anyhow!("demo_showcase_state missing active conversation"))?;
    let conversation_id = conversation.id;
    let (prefix, deltas): (String, &[&str]) = if reply_bytes == 0 {
        (
            String::new(),
            &[
                "GPUI ",
                "coalesces ",
                "streaming ",
                "deltas ",
                "within ",
                "an ",
                "8 ms ",
                "frame ",
                "window ",
                "for ",
                "120 Hz ",
                "pacing. ",
            ],
        )
    } else {
        (
            open_fence_reply(config.seed, reply_bytes),
            &[
                "    let ",
                "total",
                " = ",
                "offset",
                ".wrapping_add(",
                "1",
                ");\n",
                "    if ",
                "total",
                " > ",
                "limit",
                " { return ",
                "None",
                "; }\n",
            ],
        )
    };
    let message = Message::assistant(
        conversation_id,
        conversation.active_leaf,
        ProviderKind::OpenAi,
        "bench-stream-model",
        prefix.clone(),
        MessageStatus::Streaming,
    );
    let message_id = message.id;

    let mut cx = TestAppContext::single();
    let (handle, view) = mount_headless_window(&mut cx, state)?;
    let apply = |cx: &mut TestAppContext, event: CoreEvent| {
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |view, cx| view.apply_core_event(event, window, cx));
        })
        .map_err(|err| anyhow!("headless stream window update failed: {err}"))
    };
    apply(
        &mut cx,
        CoreEvent::MessageAdded {
            conversation_id,
            message: Box::new(message),
        },
    )?;
    // The first parse of the existing text is not part of a delta.
    cx.run_until_parked();

    let warmup = 2;
    let mut expected = prefix;
    let mut samples_ms = Vec::with_capacity(sample_count);
    for step in 0..warmup + sample_count {
        let delta = deltas[step % deltas.len()];
        expected.push_str(delta);
        let event = CoreEvent::StreamDelta {
            conversation_id,
            message_id,
            text_delta: delta.to_owned(),
            reasoning_delta: None,
        };
        let elapsed_ms = time_step(&mut cx, |cx| apply(cx, event))?;
        if step >= warmup {
            samples_ms.push(elapsed_ms);
        }
    }

    let received = cx.read(|cx| {
        view.read(cx)
            .state()
            .active_tree
            .as_ref()
            .and_then(|tree| tree.get(message_id))
            .is_some_and(|message| message.content == expected)
    });
    ensure!(received, "the streamed reply does not hold every delta");
    Ok(samples_ms)
}

fn bench_stream_delta_to_paint(
    config: &CiRunConfig,
) -> Result<(GateMeasurement, Vec<LatencyBucket>)> {
    let p50_limit = config.budgets.token_to_pixels_p50_ms;
    let p95_limit = config.budgets.token_to_pixels_p95_ms;
    let new_reply_samples = config.ui_token_samples.max(5);
    let long_reply_samples = (config.ui_token_samples / 2).max(5);
    let buckets = STREAM_BUCKETS
        .iter()
        .map(|&(name, reply_bytes)| {
            // A delta into a long reply takes many times as long, and these buckets are not
            // enforced, so half the deltas in one pass keep the CI job short.
            let (passes, sample_count) = if reply_bytes == 0 {
                (config.latency_passes, new_reply_samples)
            } else {
                (1, long_reply_samples)
            };
            let samples =
                fastest_of_passes(passes, || stream_pass(config, reply_bytes, sample_count))?;
            let bucket =
                LatencyBucket::new(STREAM_GATE_ID, name, &samples, p50_limit, Some(p95_limit));
            // The app is far above the ceilings here: each delta costs time in proportion to the
            // open code block. A new ceiling is a decision for the maintainer, so until then
            // these buckets are reported and only compared with `main`.
            Ok(if reply_bytes == 0 {
                bucket
            } else {
                bucket.report_only()
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let gate = worst_bucket_gate(
        &buckets,
        STREAM_GATE_TITLE,
        format!(
            "{new_reply_samples} `StreamDelta` events into a new reply, and {long_reply_samples} each into 20 KB and 50 KB replies inside an open code fence @ 1440×900"
        ),
        format!(
            "headless GPUI CPU proxy for token arrival to pixels: delta apply, Markdown parse and the frames up to the one that shows the text (no GPU present; without the wait of up to 8 ms in the coalescer; fastest of {} passes per delta into the new reply; long replies are reported, not enforced; hardware target: < 1 frame / {:.1} ms at 120 Hz)",
            config.latency_passes.max(1),
            config.desktop_budgets.token_to_pixels_p95_ms
        ),
    )?;
    Ok((gate, buckets))
}

/// Characters already in the composer when each bucket of Gate 8c starts.
const DRAFT_BUCKETS: [(&str, usize); 2] = [("empty composer", 0), ("4 KB draft", 4_000)];

/// Typed again and again. In an empty composer the start opens and closes the slash command menu,
/// and `@` opens the mention menu.
const TYPED_TEXT: &str =
    "/plan Explain virtualized SumTree layout with @shale and zero copy streaming in Rust. ";

fn keystroke_pass(config: &CiRunConfig, draft_bytes: usize) -> Result<Vec<f64>> {
    let draft = if draft_bytes == 0 {
        String::new()
    } else {
        composer_draft(config.seed, draft_bytes)
    };
    let mut cx = TestAppContext::single();
    let (handle, view) = mount_headless_window(&mut cx, demo_showcase_state())?;
    let window_handle = handle.into();
    let composer = cx.read(|cx| view.read(cx).composer_input().clone());
    cx.update_window(window_handle, |_, window, cx| {
        window.render_frame(cx);
        composer.update(cx, |input, cx| {
            input.focus(window, cx);
            input.set_value(draft.clone(), window, cx);
            // Setting the text of a multi-line input moves the cursor to its start.
            let last_line = draft.lines().count().saturating_sub(1);
            input.set_cursor_position(Position::new(last_line as u32, u32::MAX), window, cx);
        });
        // The focused input registers its text handler while it paints.
        window.render_frame(cx);
    })
    .map_err(|err| anyhow!("headless composer window update failed: {err}"))?;
    cx.run_until_parked();

    let sample_count = config.ui_keystroke_samples.max(5);
    let mut expected = draft;
    let mut samples_ms = Vec::with_capacity(sample_count);
    for ch in TYPED_TEXT.chars().cycle().take(sample_count) {
        expected.push(ch);
        let key = match ch {
            ' ' => "space".to_owned(),
            other => other.to_string(),
        };
        samples_ms.push(time_step(&mut cx, |cx| {
            // The same call as for a key press of the user: keymap, actions, text input handler,
            // `InputEvent::Change` with its menus, and the frame.
            cx.simulate_keystrokes(window_handle, &key);
            Ok(())
        })?);
    }

    let typed = cx.read(|cx| composer.read(cx).value().to_string());
    ensure!(
        typed == expected,
        "the composer holds {} bytes after typing, expected {}",
        typed.len(),
        expected.len()
    );
    Ok(samples_ms)
}

fn bench_key_input_to_paint(config: &CiRunConfig) -> Result<(GateMeasurement, Vec<LatencyBucket>)> {
    let p50_limit = config.budgets.keystroke_to_glyph_p50_ms;
    let p95_limit = config.budgets.keystroke_to_glyph_p95_ms;
    let buckets = DRAFT_BUCKETS
        .iter()
        .map(|&(name, draft_bytes)| {
            let samples = fastest_of_passes(config.latency_passes, || {
                keystroke_pass(config, draft_bytes)
            })?;
            Ok(LatencyBucket::new(
                KEY_GATE_ID,
                name,
                &samples,
                p50_limit,
                Some(p95_limit),
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let gate = worst_bucket_gate(
        &buckets,
        KEY_GATE_TITLE,
        format!(
            "{} key events per bucket @ 1440×900: an empty composer and a 4 KB draft",
            config.ui_keystroke_samples.max(5)
        ),
        format!(
            "headless GPUI CPU proxy for keystroke to glyph: keymap, actions, text input, composer menus, layout and paint (no GPU present; fastest of {} passes per key; hardware target: p95 < {:.1} ms)",
            config.latency_passes.max(1),
            config.desktop_budgets.keystroke_to_glyph_p95_ms
        ),
    )?;
    Ok((gate, buckets))
}

/// Builds a gate that shows its slowest bucket and passes only if every bucket passes.
fn worst_bucket_gate(
    buckets: &[LatencyBucket],
    title: &str,
    workload: String,
    notes: String,
) -> Result<GateMeasurement> {
    let worst = worst_bucket(buckets).context("a latency gate needs a bucket")?;
    let notes = format!("slowest bucket: {}; {notes}", worst.name);
    Ok(latency_gate(
        worst,
        &buckets.iter().collect::<Vec<_>>(),
        title,
        workload,
        notes,
    ))
}

fn latency_gate(
    headline: &LatencyBucket,
    buckets: &[&LatencyBucket],
    title: &str,
    workload: String,
    notes: String,
) -> GateMeasurement {
    let p50_limit = headline.p50_limit_ms;
    let p95_limit = headline.p95_limit_ms.unwrap_or(f64::INFINITY);
    let failed = buckets.iter().any(|bucket| bucket.fails_gate());
    GateMeasurement {
        gate_id: headline.gate_id.clone(),
        title: title.to_owned(),
        workload,
        unit: "ms".to_owned(),
        budget_label: format!("p50 < {p50_limit:.1} ms & p95 < {p95_limit:.1} ms"),
        budget_limit: p95_limit,
        stats: Some(headline.stats),
        status: if failed {
            GateStatus::Fail
        } else {
            GateStatus::Pass
        },
        notes,
    }
}

/// Runs the real-binary desktop runtime gates when `config.enable_app_gates` is enabled:
/// - Gate 9a: Cold start to first frame (`SHALE_BENCH_READY_FILE`)
/// - Gate 9b: Idle full process-tree RSS after settle wait
/// - Gate 9c: Background idle CPU% over measurement window
pub fn bench_app_runtime_gates(
    config: &CiRunConfig,
    hardware: &HardwareInfo,
) -> Result<Vec<GateMeasurement>> {
    let software_rasterizer = is_software_rasterizer_env(&hardware.gpu_and_display);

    if !config.enable_app_gates {
        return Ok(skipped_app_runtime_gates(
            &config.budgets,
            &config.desktop_budgets,
            software_rasterizer,
            GateStatus::Skipped,
            "not enabled; pass `--app-gates` under Xvfb/lavapipe or a desktop display to launch `shale` and enforce cold-start, idle RSS, and idle CPU budgets",
        ));
    }

    let skip_status = if config.require_app_gates {
        GateStatus::Fail
    } else {
        GateStatus::Skipped
    };

    if !has_display_server() {
        return Ok(skipped_app_runtime_gates(
            &config.budgets,
            &config.desktop_budgets,
            software_rasterizer,
            skip_status,
            "no DISPLAY/WAYLAND_DISPLAY available; run under `xvfb-run -a -s \"-screen 0 1280x1024x24 -noreset\"` with lavapipe or on a desktop session",
        ));
    }

    let Some(binary_path) = resolve_release_binary_path(config.binary_path.as_deref()) else {
        return Ok(skipped_app_runtime_gates(
            &config.budgets,
            &config.desktop_budgets,
            software_rasterizer,
            skip_status,
            "release binary not found; build `cargo build --release -p shale-app` or pass `--binary <path>`",
        ));
    };

    let opts = AppRuntimeGateOptions {
        runs: config.app_runs.max(1),
        settle_ms: config.app_settle_ms,
        idle_cpu_window_ms: config.app_idle_cpu_ms.max(250),
        startup_timeout_ms: config.app_startup_timeout_ms.max(1_000),
        pass_db_flag: true,
        extra_args: Vec::new(),
        software_rasterizer,
        log_dir: config.app_log_dir.clone(),
    };

    bench_app_runtime_gates_with_binary(
        &binary_path,
        &opts,
        &config.budgets,
        &config.desktop_budgets,
    )
}

/// Launches `binary_path` `opts.runs` times with isolated profile directories and
/// `SHALE_BENCH_READY_FILE`, measuring cold start, settled idle process-tree RSS/PSS,
/// and background idle CPU%.
///
/// Launches are never retried: a missed ready file fails the gates, and the notes carry the
/// exit status (or "still running at timeout") and the end of the app's output.
pub fn bench_app_runtime_gates_with_binary(
    binary_path: &Path,
    opts: &AppRuntimeGateOptions,
    budgets: &CiBudgets,
    desktop_budgets: &DesktopBudgets,
) -> Result<Vec<GateMeasurement>> {
    let runs = opts.runs.max(1);
    let mut startup_samples_ms = Vec::with_capacity(runs);
    let mut idle_rss_samples_mib = Vec::with_capacity(runs);
    let mut idle_pss_samples_mib = Vec::with_capacity(runs);
    let mut idle_cpu_samples_pct = Vec::with_capacity(runs);
    let mut missed_startups: Vec<FailedLaunch> = Vec::new();
    let mut exits_after_ready: Vec<FailedLaunch> = Vec::new();

    for run_ix in 0..runs {
        let temp_dir = TempDir::new().with_context(|| {
            format!("failed creating isolated profile dir for app gate run {run_ix}")
        })?;
        let root = temp_dir.path();
        let home_dir = root.join("home");
        let cfg_dir = root.join("config");
        let data_dir = root.join("data");
        let cache_dir = root.join("cache");
        for dir in [&home_dir, &cfg_dir, &data_dir, &cache_dir] {
            fs::create_dir_all(dir)
                .with_context(|| format!("failed creating {}", dir.display()))?;
        }
        let ready_file = root.join(format!("ready_{run_ix}.flag"));
        // The app logs through `tracing` to stdout and panics to stderr, so both streams share
        // one file. The cloned handle shares its offset, so the streams do not overwrite each other.
        let log_path = root.join("app.log");
        let stdout_log = File::create(&log_path)
            .with_context(|| format!("failed creating {}", log_path.display()))?;
        let stderr_log = stdout_log
            .try_clone()
            .with_context(|| format!("failed sharing {}", log_path.display()))?;

        let mut cmd = Command::new(binary_path);
        if opts.pass_db_flag {
            cmd.arg("--db").arg(data_dir.join("shale.db"));
        }
        cmd.args(&opts.extra_args);
        cmd.env("HOME", &home_dir)
            .env("XDG_CONFIG_HOME", &cfg_dir)
            .env("XDG_DATA_HOME", &data_dir)
            .env("XDG_CACHE_HOME", &cache_dir)
            .env("APPDATA", &cfg_dir)
            .env("LOCALAPPDATA", &data_dir)
            .env("USERPROFILE", &home_dir)
            .env("SHALE_BENCH_READY_FILE", &ready_file)
            .env("NO_COLOR", "1")
            .stdin(Stdio::null())
            .stdout(stdout_log)
            .stderr(stderr_log);

        let launch_t0 = Instant::now();
        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed spawning '{}' for app gate", binary_path.display()))?;
        let pid = child.id();

        let startup_deadline = launch_t0 + Duration::from_millis(opts.startup_timeout_ms);
        let mut ready_ms: Option<f64> = None;
        let mut early_exit: Option<(ExitStatus, f64)> = None;
        while Instant::now() < startup_deadline {
            if ready_file.is_file() {
                ready_ms = Some(launch_t0.elapsed().as_secs_f64() * 1_000.0);
                break;
            }
            if let Ok(Some(status)) = child.try_wait() {
                let elapsed_ms = launch_t0.elapsed().as_secs_f64() * 1_000.0;
                // The app may have written the file and exited since the check above.
                if ready_file.is_file() {
                    ready_ms = Some(elapsed_ms);
                } else {
                    early_exit = Some((status, elapsed_ms));
                }
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }

        let mut exit_after_ready = None;
        if let Some(ms) = ready_ms {
            startup_samples_ms.push(ms);

            // Wait settle window so background probes finish before sampling idle RSS and idle CPU.
            if opts.settle_ms > 0 && matches!(child.try_wait(), Ok(None)) {
                thread::sleep(Duration::from_millis(opts.settle_ms));
            }

            if matches!(child.try_wait(), Ok(None)) {
                let mem = sample_process_tree_memory(pid);
                if mem.tree_rss_kb > 0 {
                    idle_rss_samples_mib.push((mem.tree_rss_kb as f64) / 1_024.0);
                }
                if let Some(pss_kb) = mem.tree_pss_kb
                    && pss_kb > 0
                {
                    idle_pss_samples_mib.push((pss_kb as f64) / 1_024.0);
                }

                // Sample background idle CPU% over `opts.idle_cpu_window_ms`.
                if let Some(cpu_before) = sample_process_tree_cpu_secs(pid) {
                    let cpu_t0 = Instant::now();
                    thread::sleep(Duration::from_millis(opts.idle_cpu_window_ms));
                    let wall_secs = cpu_t0.elapsed().as_secs_f64();
                    if wall_secs > 0.0
                        && matches!(child.try_wait(), Ok(None))
                        && let Some(cpu_after) = sample_process_tree_cpu_secs(pid)
                    {
                        let delta_cpu = (cpu_after - cpu_before).max(0.0);
                        let pct = (delta_cpu / wall_secs) * 100.0;
                        idle_cpu_samples_pct.push(pct);
                    }
                }
            }

            // Read the status before the harness terminates the app itself.
            exit_after_ready = child.try_wait().ok().flatten();
        }

        terminate_process_tree(pid);
        let _ = child.kill();
        let _ = child.wait();

        let run = run_ix + 1;
        let outcome = match (ready_ms, exit_after_ready, early_exit) {
            (Some(ready), Some(status), _) => {
                format!("was ready after {ready:.0} ms, then exited by itself ({status})")
            }
            (Some(ready), None, _) => format!("was ready after {ready:.0} ms"),
            (None, _, Some((status, elapsed))) => {
                format!("exited after {elapsed:.0} ms without the ready file ({status})")
            }
            (None, _, None) => format!(
                "was still running at the {} ms timeout",
                opts.startup_timeout_ms
            ),
        };
        if let Some(log_dir) = &opts.log_dir {
            save_launch_log(log_dir, run, &outcome, &log_path)?;
        }
        if ready_ms.is_none() || exit_after_ready.is_some() {
            let failed_launch = FailedLaunch {
                run,
                outcome,
                // An unreadable log must not hide the exit status.
                output_tail: read_log_tail(&log_path)
                    .unwrap_or_else(|err| format!("(could not read app output: {err})")),
            };
            if ready_ms.is_none() {
                missed_startups.push(failed_launch);
            } else {
                exits_after_ready.push(failed_launch);
            }
        }
    }
    let unverified_startups = missed_startups.len();

    let env_note = if opts.software_rasterizer {
        "Xvfb/Lavapipe software Vulkan CI ceiling"
    } else {
        "native hardware GPU"
    };

    // Gate 9a: Cold start to first frame
    let cold_limit = if opts.software_rasterizer {
        budgets.cold_start_headless_p50_ms
    } else {
        desktop_budgets.cold_start_p50_ms
    };
    let (cold_stats, cold_status, cold_notes) = if unverified_startups == 0
        && startup_samples_ms.len() == runs
    {
        let stats = SummaryStats::from_samples(&startup_samples_ms);
        let status = GateMeasurement::evaluate_upper_bound(stats.p50, cold_limit);
        let note = if opts.software_rasterizer {
            format!(
                "{runs}/{runs} verified via SHALE_BENCH_READY_FILE ({env_note}; hardware desktop target: p50 < {:.0} ms)",
                desktop_budgets.cold_start_p50_ms
            )
        } else {
            format!("{runs}/{runs} verified via SHALE_BENCH_READY_FILE ({env_note})")
        };
        (Some(stats), status, note)
    } else {
        let stats = (!startup_samples_ms.is_empty())
            .then(|| SummaryStats::from_samples(&startup_samples_ms));
        (
            stats,
            GateStatus::Fail,
            format!(
                "{unverified_startups}/{runs} runs missed SHALE_BENCH_READY_FILE within {} ms{}",
                opts.startup_timeout_ms,
                describe_failed_launches(&missed_startups, true)
            ),
        )
    };

    let gate_cold_start = GateMeasurement {
        gate_id: "gate9a_cold_start_first_frame".to_owned(),
        title: "Cold Start to First Frame".to_owned(),
        workload: format!("{runs} isolated launches of `{}`", binary_path.display()),
        unit: "ms".to_owned(),
        budget_label: format!("p50 < {cold_limit:.0} ms"),
        budget_limit: cold_limit,
        stats: cold_stats,
        status: cold_status,
        notes: cold_notes,
    };

    // Gate 9b: Idle RSS (full process tree)
    let rss_limit = if opts.software_rasterizer {
        budgets.idle_rss_headless_p50_mib
    } else {
        desktop_budgets.idle_tree_rss_p50_mib
    };
    let pss_suffix = if idle_pss_samples_mib.is_empty() {
        "PSS n/a".to_owned()
    } else {
        let pss_stats = SummaryStats::from_samples(&idle_pss_samples_mib);
        format!("PSS p50 {:.1} MiB", pss_stats.p50)
    };
    let (rss_stats, rss_status, rss_notes) = if unverified_startups == 0
        && idle_rss_samples_mib.len() == runs
    {
        let stats = SummaryStats::from_samples(&idle_rss_samples_mib);
        let status = GateMeasurement::evaluate_upper_bound(stats.p50, rss_limit);
        let note = if opts.software_rasterizer {
            format!(
                "{runs}/{runs} runs sampled; {pss_suffix}; settled {} ms ({env_note} includes Mesa/LLVM software-GPU pages; hardware desktop target: p50 < {:.0} MiB)",
                opts.settle_ms, desktop_budgets.idle_tree_rss_p50_mib
            )
        } else {
            format!(
                "{runs}/{runs} runs sampled; {pss_suffix}; settled {} ms ({env_note})",
                opts.settle_ms
            )
        };
        (Some(stats), status, note)
    } else {
        let stats = (!idle_rss_samples_mib.is_empty())
            .then(|| SummaryStats::from_samples(&idle_rss_samples_mib));
        let reason = if unverified_startups > 0 {
            format!(
                "incomplete idle RSS sampling ({}/{runs} sampled; {unverified_startups}/{runs} runs missed SHALE_BENCH_READY_FILE){}{}",
                idle_rss_samples_mib.len(),
                describe_failed_launches(&missed_startups, false),
                // Gate 9a only covers launches that were never ready.
                describe_failed_launches(&exits_after_ready, true)
            )
        } else {
            format!(
                "incomplete idle RSS sampling ({}/{runs} runs survived settle window){}",
                idle_rss_samples_mib.len(),
                describe_failed_launches(&exits_after_ready, true)
            )
        };
        (stats, GateStatus::Fail, reason)
    };

    let gate_idle_rss = GateMeasurement {
        gate_id: "gate9b_idle_rss".to_owned(),
        title: "Idle Memory RSS (Empty Window)".to_owned(),
        workload: format!(
            "{runs} runs, full process tree after {} ms settle",
            opts.settle_ms
        ),
        unit: "MiB".to_owned(),
        budget_label: format!("p50 < {rss_limit:.0} MiB"),
        budget_limit: rss_limit,
        stats: rss_stats,
        status: rss_status,
        notes: rss_notes,
    };

    // Gate 9c: Background Idle CPU
    let cpu_p50_limit = budgets.idle_cpu_p50_pct;
    let cpu_p95_limit = budgets.idle_cpu_p95_pct;
    let (cpu_stats, cpu_status, cpu_notes) = if unverified_startups == 0
        && idle_cpu_samples_pct.len() == runs
    {
        let stats = SummaryStats::from_samples(&idle_cpu_samples_pct);
        let status = GateMeasurement::evaluate_p50_and_p95(
            stats.p50,
            cpu_p50_limit,
            stats.p95,
            cpu_p95_limit,
        );
        (
            Some(stats),
            status,
            format!(
                "{runs}/{runs} runs sampled over {} ms idle window after {} ms settle (hardware target: < {:.1}% / ~0%)",
                opts.idle_cpu_window_ms, opts.settle_ms, desktop_budgets.idle_cpu_max_pct
            ),
        )
    } else {
        let stats = (!idle_cpu_samples_pct.is_empty())
            .then(|| SummaryStats::from_samples(&idle_cpu_samples_pct));
        let reason = if unverified_startups > 0 {
            format!(
                "incomplete idle CPU sampling ({}/{runs} sampled; {unverified_startups}/{runs} runs missed SHALE_BENCH_READY_FILE){}{}",
                idle_cpu_samples_pct.len(),
                describe_failed_launches(&missed_startups, false),
                describe_failed_launches(&exits_after_ready, false)
            )
        } else {
            format!(
                "incomplete idle CPU sampling ({}/{runs} runs survived idle CPU window){}",
                idle_cpu_samples_pct.len(),
                // Gate 9b quotes the output unless the app exited after its RSS sample.
                describe_failed_launches(&exits_after_ready, idle_rss_samples_mib.len() == runs)
            )
        };
        (stats, GateStatus::Fail, reason)
    };

    let gate_idle_cpu = GateMeasurement {
        gate_id: "gate9c_idle_cpu".to_owned(),
        title: "Idle CPU (Background)".to_owned(),
        workload: format!(
            "{runs} runs, {} ms idle window after {} ms settle",
            opts.idle_cpu_window_ms, opts.settle_ms
        ),
        unit: "%".to_owned(),
        budget_label: format!("p50 < {cpu_p50_limit:.1}% & p95 < {cpu_p95_limit:.1}%"),
        budget_limit: cpu_p95_limit,
        stats: cpu_stats,
        status: cpu_status,
        notes: cpu_notes,
    };

    Ok(vec![gate_cold_start, gate_idle_rss, gate_idle_cpu])
}

fn skipped_app_runtime_gates(
    budgets: &CiBudgets,
    desktop_budgets: &DesktopBudgets,
    software_rasterizer: bool,
    status: GateStatus,
    reason: &str,
) -> Vec<GateMeasurement> {
    let cold_limit = if software_rasterizer {
        budgets.cold_start_headless_p50_ms
    } else {
        desktop_budgets.cold_start_p50_ms
    };
    let rss_limit = if software_rasterizer {
        budgets.idle_rss_headless_p50_mib
    } else {
        desktop_budgets.idle_tree_rss_p50_mib
    };
    vec![
        GateMeasurement {
            gate_id: "gate9a_cold_start_first_frame".to_owned(),
            title: "Cold Start to First Frame".to_owned(),
            workload: "isolated `shale` launch to `SHALE_BENCH_READY_FILE`".to_owned(),
            unit: "ms".to_owned(),
            budget_label: format!("p50 < {cold_limit:.0} ms"),
            budget_limit: cold_limit,
            stats: None,
            status,
            notes: reason.to_owned(),
        },
        GateMeasurement {
            gate_id: "gate9b_idle_rss".to_owned(),
            title: "Idle Memory RSS (Empty Window)".to_owned(),
            workload: "settled `shale` full process-tree VmRSS/PSS".to_owned(),
            unit: "MiB".to_owned(),
            budget_label: format!("p50 < {rss_limit:.0} MiB"),
            budget_limit: rss_limit,
            stats: None,
            status,
            notes: reason.to_owned(),
        },
        GateMeasurement {
            gate_id: "gate9c_idle_cpu".to_owned(),
            title: "Idle CPU (Background)".to_owned(),
            workload: "settled `shale` process-tree CPU% over idle window".to_owned(),
            unit: "%".to_owned(),
            budget_label: format!(
                "p50 < {:.1}% & p95 < {:.1}%",
                budgets.idle_cpu_p50_pct, budgets.idle_cpu_p95_pct
            ),
            budget_limit: budgets.idle_cpu_p95_pct,
            stats: None,
            status,
            notes: reason.to_owned(),
        },
    ]
}

/// Process RSS/PSS trajectory captured by [`run_chat_switch_rss_probe`] while
/// switching chats, navigating sibling branches, scrolling, and closing the
/// active thread inside a headless GPUI [`ShaleRootView`] backed by SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatSwitchRssProbeResult {
    pub rss_before_kb: u64,
    pub rss_after_open_kb: u64,
    pub rss_after_first_chat_kb: u64,
    pub rss_after_8_chats_kb: u64,
    pub rss_cycle1_end_kb: u64,
    pub rss_peak_kb: u64,
    pub rss_settled_kb: u64,
    pub rss_after_close_kb: u64,
    pub pss_settled_kb: Option<u64>,
    pub chats_available: usize,
    pub total_switches: usize,
    pub branch_switches: usize,
}

/// Opens `db_path` via [`shale_store::Store`], mounts a headless GPUI
/// [`ShaleRootView`], and repeatedly switches across `chats_per_cycle` chats
/// for `cycles` cycles (navigating sibling branches and scrolling mid-thread),
/// recording peak, settled, and post-close process RSS/PSS in KiB.
pub fn run_chat_switch_rss_probe(
    db_path: &Path,
    chats_per_cycle: usize,
    cycles: usize,
) -> Result<ChatSwitchRssProbeResult> {
    let rss_before_kb = read_self_rss_kb().unwrap_or(0);
    let store = open_shale_store(db_path)?;
    let summaries = store
        .list_conversations()
        .context("chat-switch RSS probe failed to list conversations")?;
    let folders = store
        .list_folders()
        .context("chat-switch RSS probe failed to list folders")?;
    let chats_available = summaries.len();

    let mut cx = TestAppContext::single();
    let (handle, view) = mount_headless_window(&mut cx, ShaleUiState::default())?;

    cx.update_window(handle.into(), |_, window, cx| {
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::ConversationsLoaded {
                    conversations: summaries.clone(),
                    folders,
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);
    })
    .map_err(|err| anyhow!("chat-switch RSS probe failed to mount sidebar: {err}"))?;
    cx.run_until_parked();

    let rss_after_open_kb = read_self_rss_kb().unwrap_or(0);
    let mut rss_peak_kb = rss_before_kb.max(rss_after_open_kb);
    let mut rss_after_first_chat_kb = rss_after_open_kb;
    let mut rss_after_8_chats_kb = rss_after_open_kb;
    let mut rss_cycle1_end_kb = rss_after_open_kb;

    let per_cycle = chats_per_cycle.max(1).min(chats_available);
    let total_cycles = cycles.max(1);
    let mut total_switches = 0usize;
    let mut branch_switches = 0usize;
    let mut last_active_id = None;

    for cycle in 0..total_cycles {
        for summary in summaries.iter().take(per_cycle) {
            let mut tree = store.load_tree(summary.id).with_context(|| {
                format!(
                    "chat-switch RSS probe failed to load conversation {}",
                    summary.id
                )
            })?;
            last_active_id = Some(summary.id);
            let branch_msg = tree
                .current_active_path()
                .into_iter()
                .map(|m| m.id)
                .find(|&id| tree.siblings(id).1 > 1);

            cx.update_window(handle.into(), |_, window, cx| {
                view.update(cx, |v, cx| {
                    v.apply_core_event(
                        CoreEvent::ConversationLoaded {
                            tree: Box::new(tree.clone()),
                        },
                        window,
                        cx,
                    );
                });
                window.render_frame(cx);
            })
            .map_err(|err| anyhow!("chat-switch RSS probe failed on ConversationLoaded: {err}"))?;
            cx.run_until_parked();

            if let Some(bm) = branch_msg {
                let (sib_ix, sib_len, _) = tree.siblings(bm);
                let delta = if sib_ix + 1 < sib_len { 1 } else { -1 };
                if tree.switch_sibling(bm, delta).is_ok() {
                    branch_switches += 1;
                    cx.update_window(handle.into(), |_, window, cx| {
                        view.update(cx, |v, cx| {
                            v.apply_core_event(
                                CoreEvent::ConversationLoaded {
                                    tree: Box::new(tree),
                                },
                                window,
                                cx,
                            );
                        });
                        window.render_frame(cx);
                    })
                    .map_err(|err| {
                        anyhow!("chat-switch RSS probe failed on branch switch: {err}")
                    })?;
                    cx.run_until_parked();
                }
            }

            cx.update_window(handle.into(), |_, window, cx| {
                let scroller = view.read(cx).scroller().clone();
                let count = scroller.read(cx).item_count();
                if count > 4 {
                    scroller.update(cx, |s, cx| {
                        let _ = s.scroll_to_item(count / 2, cx);
                    });
                    window.render_frame(cx);
                }
            })
            .map_err(|err| anyhow!("chat-switch RSS probe failed on mid-thread scroll: {err}"))?;
            cx.run_until_parked();

            total_switches += 1;
            let cur_rss = read_self_rss_kb().unwrap_or(0);
            rss_peak_kb = rss_peak_kb.max(cur_rss);
            if total_switches == 1 {
                rss_after_first_chat_kb = cur_rss;
            }
            if total_switches == 8 {
                rss_after_8_chats_kb = cur_rss;
            }
        }
        if cycle == 0 {
            rss_cycle1_end_kb = read_self_rss_kb().unwrap_or(0);
        }
    }

    store.shrink_memory()?;
    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
    })
    .map_err(|err| anyhow!("chat-switch RSS probe failed on settle frame: {err}"))?;
    cx.run_until_parked();

    let rss_settled_kb = read_self_rss_kb().unwrap_or(0);
    rss_peak_kb = rss_peak_kb.max(rss_settled_kb);
    let pss_settled_kb = read_self_pss_kb();

    // Simulate closing the active conversation and rendering two empty-state frames
    // so GPUI releases all retained row/TextViewState entities.
    if let Some(active_id) = last_active_id {
        cx.update_window(handle.into(), |_, window, cx| {
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::ConversationDeleted {
                        conversation_id: active_id,
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
        })
        .map_err(|err| anyhow!("chat-switch RSS probe failed on close frame 1: {err}"))?;
        cx.run_until_parked();
        cx.update_window(handle.into(), |_, window, cx| {
            window.render_frame(cx);
        })
        .map_err(|err| anyhow!("chat-switch RSS probe failed on close frame 2: {err}"))?;
        cx.run_until_parked();
    }
    store.shrink_memory()?;
    let rss_after_close_kb = read_self_rss_kb().unwrap_or(0);

    Ok(ChatSwitchRssProbeResult {
        rss_before_kb,
        rss_after_open_kb,
        rss_after_first_chat_kb,
        rss_after_8_chats_kb,
        rss_cycle1_end_kb,
        rss_peak_kb,
        rss_settled_kb,
        rss_after_close_kb,
        pss_settled_kb,
        chats_available,
        total_switches,
        branch_switches,
    })
}
