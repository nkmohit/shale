//! Headless GPUI render/interaction gates (10k scroll, token-to-pixels, keystroke-to-glyph)
//! and real-binary desktop runtime gates (cold start, idle RSS, idle CPU).

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use gpui_kit::base::Root;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, TestAppContext, WindowHandle, px, size};
use serde::{Deserialize, Serialize};
use shale_core::{CoreEvent, Message, MessageStatus, ProviderKind};
use shale_ui::{
    CommandCallback, ShaleRootView, ShaleUiState, benchmark_10k_state, demo_showcase_state,
    register_keybindings,
};
use tempfile::TempDir;

use crate::budgets::{CiBudgets, DesktopBudgets, GateMeasurement, GateStatus};
use crate::hardware::{
    HardwareInfo, has_display_server, is_software_rasterizer_env, read_self_pss_kb,
    read_self_rss_kb, sample_process_tree_cpu_secs, sample_process_tree_memory,
    terminate_process_tree,
};
use crate::runner::{CiRunConfig, resolve_release_binary_path};
use crate::seed::open_shale_store;
use crate::stats::SummaryStats;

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

/// Runs the three headless GPUI CPU-side render/interaction proxy gates:
/// - Gate 8a: 10,000-message virtualized scroll frame pacing (`p50` + `p95`)
/// - Gate 8b: Token arrival to rendered frame commit (`p50` + `p95`)
/// - Gate 8c: Keystroke to rendered glyph frame commit (`p50` + `p95`)
pub fn bench_headless_ui_gates(config: &CiRunConfig) -> Result<Vec<GateMeasurement>> {
    let scroll_gate = bench_scroll_10k_frame_pacing(config)?;
    let token_gate = bench_token_to_pixels(config)?;
    let keystroke_gate = bench_keystroke_to_glyph(config)?;
    Ok(vec![scroll_gate, token_gate, keystroke_gate])
}

fn bench_scroll_10k_frame_pacing(config: &CiRunConfig) -> Result<GateMeasurement> {
    let mut cx = TestAppContext::single();
    let state_10k = benchmark_10k_state();
    let total_msgs = state_10k.active_message_count();
    let (handle, view) = mount_headless_window(&mut cx, state_10k)?;

    let steps = config.ui_scroll_steps.max(5);
    let mut samples_ms = Vec::with_capacity(steps);

    cx.update_window(handle.into(), |_, window, cx| {
        let scroller = view.read(cx).scroller().clone();
        let count = scroller.read(cx).item_count();
        let max_ix = count.saturating_sub(1);
        let mid_ix = count / 2;

        // Warmup frames so font/layout caches settle before sampling.
        scroller.update(cx, |s, cx| {
            let _ = s.scroll_to_item(mid_ix, cx);
        });
        for _ in 0..3 {
            window.render_frame(cx);
        }

        // Realistic 10k scroll pacing: sequential scrolling through mid-thread plus top/tail jumps.
        for step in 0..steps {
            let target = if step == 0 {
                0
            } else if step + 1 == steps {
                max_ix
            } else {
                (mid_ix + step.saturating_mul(3)).min(max_ix)
            };
            let t0 = Instant::now();
            scroller.update(cx, |s, cx| {
                let _ = s.scroll_to_item(target, cx);
            });
            window.render_frame(cx);
            samples_ms.push(t0.elapsed().as_secs_f64() * 1_000.0);
        }
    })
    .map_err(|err| anyhow!("headless 10k scroll window update failed: {err}"))?;

    let stats = SummaryStats::from_samples(&samples_ms);
    let p50_limit = config.budgets.scroll_10k_headless_p50_ms;
    let p95_limit = config.budgets.scroll_10k_headless_p95_ms;
    let status = GateMeasurement::evaluate_p50_and_p95(stats.p50, p50_limit, stats.p95, p95_limit);
    let profile_note = if cfg!(debug_assertions) {
        "debug profile; release CI enforces tighter ceilings; "
    } else {
        ""
    };

    Ok(GateMeasurement {
        gate_id: "gate8a_scroll_10k_frame_pacing".to_owned(),
        title: "10k Scroll Frame Pacing (Headless GPUI)".to_owned(),
        workload: format!("{total_msgs} virtualized messages, {steps} scroll steps @ 1440×900"),
        unit: "ms".to_owned(),
        budget_label: format!("p50 < {p50_limit:.1} ms & p95 < {p95_limit:.1} ms"),
        budget_limit: p95_limit,
        stats: Some(stats),
        status,
        notes: format!(
            "headless GPUI CPU layout+paint proxy ({profile_note}no GPU present; hardware target: 120 Hz / p50 < {:.1} ms, p95 < {:.1} ms)",
            config.desktop_budgets.scroll_frame_p50_ms, config.desktop_budgets.scroll_frame_p95_ms
        ),
    })
}

fn bench_token_to_pixels(config: &CiRunConfig) -> Result<GateMeasurement> {
    let mut cx = TestAppContext::single();
    let state = demo_showcase_state();
    let conv_id = state
        .active_tree
        .as_ref()
        .map(|t| t.conversation().id)
        .ok_or_else(|| anyhow!("demo_showcase_state missing active conversation"))?;
    let parent_id = state
        .active_tree
        .as_ref()
        .and_then(|t| t.conversation().active_leaf);
    let (handle, view) = mount_headless_window(&mut cx, state)?;

    let sample_count = config.ui_token_samples.max(5);
    let mut samples_ms = Vec::with_capacity(sample_count);
    let stream_msg = Message::assistant(
        conv_id,
        parent_id,
        ProviderKind::OpenAi,
        "bench-stream-model",
        "",
        MessageStatus::Streaming,
    );
    let stream_msg_id = stream_msg.id;
    let tokens = [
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
    ];

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        view.update(cx, |v, cx| {
            v.apply_core_event(
                CoreEvent::MessageAdded {
                    conversation_id: conv_id,
                    message: Box::new(stream_msg),
                },
                window,
                cx,
            );
        });
        window.render_frame(cx);

        // Warmup token frames.
        for i in 0..5 {
            let chunk = tokens[i % tokens.len()].to_owned();
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::StreamDelta {
                        conversation_id: conv_id,
                        message_id: stream_msg_id,
                        text_delta: chunk,
                        reasoning_delta: None,
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
        }

        // Measured token arrival -> UI state apply -> GPUI frame commit.
        for i in 0..sample_count {
            let chunk = tokens[i % tokens.len()].to_owned();
            let t0 = Instant::now();
            view.update(cx, |v, cx| {
                v.apply_core_event(
                    CoreEvent::StreamDelta {
                        conversation_id: conv_id,
                        message_id: stream_msg_id,
                        text_delta: chunk,
                        reasoning_delta: None,
                    },
                    window,
                    cx,
                );
            });
            window.render_frame(cx);
            samples_ms.push(t0.elapsed().as_secs_f64() * 1_000.0);
        }
    })
    .map_err(|err| anyhow!("headless token-to-pixels window update failed: {err}"))?;

    let stats = SummaryStats::from_samples(&samples_ms);
    let p50_limit = config.budgets.token_to_pixels_p50_ms;
    let p95_limit = config.budgets.token_to_pixels_p95_ms;
    let status = GateMeasurement::evaluate_p50_and_p95(stats.p50, p50_limit, stats.p95, p95_limit);

    Ok(GateMeasurement {
        gate_id: "gate8b_token_to_pixels".to_owned(),
        title: "Token Arrival to Pixels (Headless GPUI)".to_owned(),
        workload: format!("{sample_count} `StreamDelta` -> `render_frame` commits @ 1440×900"),
        unit: "ms".to_owned(),
        budget_label: format!("p50 < {p50_limit:.1} ms & p95 < {p95_limit:.1} ms"),
        budget_limit: p95_limit,
        stats: Some(stats),
        status,
        notes: format!(
            "headless GPUI CPU delta-apply+paint proxy (no GPU present; hardware target: < 1 frame / {:.1} ms at 120 Hz)",
            config.desktop_budgets.token_to_pixels_p95_ms
        ),
    })
}

fn bench_keystroke_to_glyph(config: &CiRunConfig) -> Result<GateMeasurement> {
    let mut cx = TestAppContext::single();
    let (handle, view) = mount_headless_window(&mut cx, demo_showcase_state())?;

    let sample_count = config.ui_keystroke_samples.max(5);
    let mut samples_ms = Vec::with_capacity(sample_count);
    let phrase: Vec<char> = "Explain virtualized SumTree layout and zero-copy streaming in Rust."
        .chars()
        .collect();

    cx.update_window(handle.into(), |_, window, cx| {
        window.render_frame(cx);
        let composer = view.read(cx).composer_input().clone();
        let mut draft = String::new();

        // Warmup keystrokes.
        for &ch in phrase.iter().take(5) {
            draft.push(ch);
            composer.update(cx, |s, cx| {
                s.set_value(&draft, window, cx);
            });
            window.render_frame(cx);
        }

        // Measured keystroke -> composer update + token estimate -> GPUI frame commit.
        for i in 0..sample_count {
            let ch = phrase[(i + 5) % phrase.len()];
            draft.push(ch);
            let t0 = Instant::now();
            composer.update(cx, |s, cx| {
                s.set_value(&draft, window, cx);
            });
            window.render_frame(cx);
            samples_ms.push(t0.elapsed().as_secs_f64() * 1_000.0);
        }
    })
    .map_err(|err| anyhow!("headless keystroke-to-glyph window update failed: {err}"))?;

    let stats = SummaryStats::from_samples(&samples_ms);
    let p50_limit = config.budgets.keystroke_to_glyph_p50_ms;
    let p95_limit = config.budgets.keystroke_to_glyph_p95_ms;
    let status = GateMeasurement::evaluate_p50_and_p95(stats.p50, p50_limit, stats.p95, p95_limit);

    Ok(GateMeasurement {
        gate_id: "gate8c_keystroke_to_glyph".to_owned(),
        title: "Keystroke to Glyph (Headless GPUI)".to_owned(),
        workload: format!("{sample_count} composer keystrokes -> `render_frame` @ 1440×900"),
        unit: "ms".to_owned(),
        budget_label: format!("p50 < {p50_limit:.1} ms & p95 < {p95_limit:.1} ms"),
        budget_limit: p95_limit,
        stats: Some(stats),
        status,
        notes: format!(
            "headless GPUI CPU input+layout+paint proxy (no GPU present; hardware target: p95 < {:.1} ms)",
            config.desktop_budgets.keystroke_to_glyph_p95_ms
        ),
    })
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
            "no DISPLAY/WAYLAND_DISPLAY available; run under `xvfb-run -a` with lavapipe or on a desktop session",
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
    let mut unverified_startups = 0usize;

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
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let launch_t0 = Instant::now();
        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed spawning '{}' for app gate", binary_path.display()))?;
        let pid = child.id();

        let startup_deadline = launch_t0 + Duration::from_millis(opts.startup_timeout_ms);
        let mut ready_ms: Option<f64> = None;
        while Instant::now() < startup_deadline {
            if ready_file.is_file() {
                ready_ms = Some(launch_t0.elapsed().as_secs_f64() * 1_000.0);
                break;
            }
            if let Ok(Some(_)) = child.try_wait() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }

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
        } else {
            unverified_startups += 1;
        }

        terminate_process_tree(pid);
        let _ = child.kill();
        let _ = child.wait();
    }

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
                "{}/{runs} runs missed SHALE_BENCH_READY_FILE within {} ms",
                unverified_startups, opts.startup_timeout_ms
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
                "incomplete idle RSS sampling ({}/{runs} sampled; {unverified_startups}/{runs} runs missed SHALE_BENCH_READY_FILE)",
                idle_rss_samples_mib.len()
            )
        } else {
            format!(
                "incomplete idle RSS sampling ({}/{runs} runs survived settle window)",
                idle_rss_samples_mib.len()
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
                "incomplete idle CPU sampling ({}/{runs} sampled; {unverified_startups}/{runs} runs missed SHALE_BENCH_READY_FILE)",
                idle_cpu_samples_pct.len()
            )
        } else {
            format!(
                "incomplete idle CPU sampling ({}/{runs} runs survived idle CPU window)",
                idle_cpu_samples_pct.len()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seed::{DEFAULT_SEED, SeedConfig, seed_sqlite_database};

    #[test]
    fn chat_switch_50x500_rss_stays_under_budget_and_bounded_across_cycles() {
        let dir = TempDir::new().expect("temp dir");
        let db_path = dir.path().join("loaded_50x500.db");
        let cfg = SeedConfig::custom(DEFAULT_SEED ^ 0xABCD_0025, 25_000, 500);
        let (convs, msgs) = seed_sqlite_database(cfg, &db_path).expect("seed 50x500 db");
        assert_eq!(convs, 50);
        assert_eq!(msgs, 25_000);

        // Switch across 12 chats (> 8 chats) for 2 full cycles (24 switches + branch switches).
        let probe = run_chat_switch_rss_probe(&db_path, 12, 2).expect("chat-switch RSS probe");
        assert_eq!(probe.chats_available, 50);
        assert_eq!(probe.total_switches, 24);
        assert!(
            probe.branch_switches > 0,
            "50x500 profile must exercise sibling branch switches"
        );

        let peak_mib = probe.rss_peak_kb as f64 / 1024.0;
        let settled_mib = probe.rss_settled_kb as f64 / 1024.0;
        let cycle1_end_mib = probe.rss_cycle1_end_kb as f64 / 1024.0;
        let cycle2_growth_mib = settled_mib - cycle1_end_mib;
        let budget_mib = CiBudgets::default().working_set_rss_max_mib;

        assert!(
            peak_mib < budget_mib,
            "50x500 chat-switch peak RSS {peak_mib:.2} MiB exceeded {budget_mib:.0} MiB budget (probe={probe:?})"
        );
        assert!(
            settled_mib < budget_mib,
            "50x500 chat-switch settled RSS {settled_mib:.2} MiB exceeded {budget_mib:.0} MiB budget (probe={probe:?})"
        );
        assert!(
            cycle2_growth_mib < 15.0,
            "50x500 cycle-2 RSS retention growth {cycle2_growth_mib:.2} MiB indicates unbounded retention across chat switches (probe={probe:?})"
        );
    }
}
