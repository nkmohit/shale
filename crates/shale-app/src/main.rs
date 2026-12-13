//! Entry point for the Shale desktop application.

extern crate gpui_kit as gpui;

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use gpui_kit::component::TitleBar;
use gpui_kit::{AppContext as _, WindowBounds, WindowOptions, px, size};
use shale_app::{
    CliAction, CliConfig, EngineConfig, ShaleEngine, help_text, parse_args, resolve_secret_store,
    seed_demo_data, version_text,
};
use shale_core::AppCommand;
use shale_store::Store;
use shale_ui::{
    CommandCallback, ShaleRootView, ShaleUiState, apply_shale_dark, demo_showcase_state,
    register_keybindings,
};

/// Maximum number of queued [`CoreEvent`]s applied per UI event-loop wakeup.
const MAX_EVENTS_PER_TICK: usize = 64;

fn main() -> ExitCode {
    let cli_action = match parse_args(std::env::args().skip(1)) {
        Ok(action) => action,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };

    let config = match cli_action {
        CliAction::PrintHelp => {
            print!("{}", help_text());
            return ExitCode::SUCCESS;
        }
        CliAction::PrintVersion => {
            println!("{}", version_text());
            return ExitCode::SUCCESS;
        }
        CliAction::Run(cfg) => cfg,
    };

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    if let Err(err) = run_app(config) {
        eprintln!("shale failed to start: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

fn run_app(config: CliConfig) -> anyhow::Result<()> {
    let (secrets, _keychain_available) = resolve_secret_store();
    let db_path = config.resolved_db_path();
    let store = Arc::new(Store::open(&db_path, Arc::clone(&secrets))?);

    if config.demo_seed {
        let seeded = seed_demo_data(&store)?;
        if seeded > 0 {
            tracing::info!(seeded, "seeded demo conversations into local database");
        }
    }

    let engine_cfg = EngineConfig {
        rss_poll_interval: Duration::from_secs(1),
        ..EngineConfig::default()
    };
    let (engine_handle, mut event_rx) = ShaleEngine::spawn_dedicated(store, secrets, engine_cfg)?;

    let cmd_tx = engine_handle.command_sender();
    let on_command: CommandCallback = Arc::new(move |cmd: AppCommand| {
        if let Err(err) = cmd_tx.send(cmd) {
            tracing::warn!(error = %err, "engine command channel closed");
        }
    });

    let rss_atomic = engine_handle.rss_bytes_atomic();
    let quick_ask = config.quick_ask;
    let demo_seed = config.demo_seed;

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            register_keybindings(cx);
            apply_shale_dark(cx);

            let mut initial_state = if demo_seed {
                demo_showcase_state()
            } else {
                ShaleUiState::default()
            };
            let initial_rss = rss_atomic.load(Ordering::Relaxed);
            if initial_rss > 0 {
                initial_state.perf.rss_mb = (initial_rss as f64 / (1024.0 * 1024.0)) as f32;
            }

            let options = if quick_ask {
                WindowOptions {
                    window_bounds: Some(WindowBounds::centered(None, size(px(680.), px(420.)), cx)),
                    window_min_size: Some(size(px(520.), px(140.))),
                    titlebar: None,
                    ..Default::default()
                }
            } else {
                WindowOptions {
                    window_bounds: Some(WindowBounds::centered(
                        None,
                        size(px(1440.), px(900.)),
                        cx,
                    )),
                    window_min_size: Some(size(px(900.), px(600.))),
                    ..TitleBar::window_options()
                }
            };

            let open_task = gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| {
                    if quick_ask {
                        ShaleRootView::quick_ask_window(initial_state, on_command, window, cx)
                    } else {
                        ShaleRootView::with_state(initial_state, on_command, window, cx)
                    }
                })
            });

            // Bridge CoreEvents and 1-second live RSS updates into ShaleRootView
            // without ever blocking the GPUI UI thread.
            cx.spawn(async move |cx| {
                let (window_handle, view) = match open_task.await {
                    Ok(pair) => pair,
                    Err(err) => {
                        tracing::error!(error = %err, "failed to open Shale window");
                        engine_handle.shutdown();
                        return;
                    }
                };

                // Periodic 1s live RSS telemetry updater (reads atomic updated off-thread).
                let rss_view = view.clone();
                let rss_source = Arc::clone(&rss_atomic);
                cx.spawn(async move |cx| {
                    loop {
                        cx.background_executor().timer(Duration::from_secs(1)).await;
                        let bytes = rss_source.load(Ordering::Relaxed);
                        if bytes == 0 {
                            continue;
                        }
                        let rss_mb = (bytes as f64 / (1024.0 * 1024.0)) as f32;
                        let updated = window_handle.update(cx, |_, _, cx| {
                            rss_view.update(cx, |v, cx| {
                                if (v.state().perf.rss_mb - rss_mb).abs() >= 0.1 {
                                    v.state_mut().perf.rss_mb = rss_mb;
                                    cx.notify();
                                }
                            });
                        });
                        if updated.is_err() {
                            break;
                        }
                    }
                })
                .detach();

                // Stream CoreEvents from the background engine into ShaleRootView.
                while let Some(first_event) = event_rx.recv().await {
                    let mut batch = Vec::with_capacity(8);
                    batch.push(first_event);
                    while batch.len() < MAX_EVENTS_PER_TICK {
                        match event_rx.try_recv() {
                            Ok(ev) => batch.push(ev),
                            Err(_) => break,
                        }
                    }

                    let updated = window_handle.update(cx, |_, window, cx| {
                        view.update(cx, |v, cx| {
                            for ev in batch {
                                v.apply_core_event(ev, window, cx);
                            }
                        });
                    });
                    if updated.is_err() {
                        break;
                    }
                }

                engine_handle.shutdown();
            })
            .detach();
        });

    Ok(())
}
