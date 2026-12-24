//! Measures the memory of the background engine on a new, empty database.
//!
//! ```text
//! cargo run --release -p shale-app --locked --example engine_idle_memory -- [launches] [settle seconds]
//! ```
//!
//! Every launch is a new process that opens a temporary database, starts the engine the
//! way the app does, receives its events, and waits. The output is the median and the
//! range of the resident memory (RSS). No window opens, and the OS keychain and the
//! user's profile are not touched, so the numbers leave out everything the UI and the
//! GPU driver need. They show what a change to the engine, the database or the network
//! code saves, not whether the app meets its 50 MiB budget: `shale-bench ci --app-gates`
//! measures that.
//!
//! To compare two versions, run this file on both. It uses no API that changed recently.

use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use shale_app::{EngineConfig, ShaleEngine, sample_process_rss_bytes};
use shale_core::{CoreEvent, SecretStore};
use shale_store::{MemorySecretStore, Store};

/// Marks the process that runs the engine. The one the user starts only collects results.
const CHILD_ARGUMENT: &str = "--measure-once";
const DEFAULT_LAUNCHES: usize = 9;
/// The settle time of the idle memory gate in `shale-bench ci`.
const DEFAULT_SETTLE_SECONDS: u64 = 5;

fn main() -> anyhow::Result<()> {
    let mut arguments: Vec<String> = std::env::args().skip(1).collect();
    if arguments.first().is_some_and(|arg| arg == CHILD_ARGUMENT) {
        arguments.remove(0);
        let seconds = arguments.first().context("missing settle time")?.parse()?;
        println!("{}", measure_once(Duration::from_secs(seconds))?);
        return Ok(());
    }

    let launches = match arguments.first() {
        Some(count) => count.parse().context("launches must be a number")?,
        None => DEFAULT_LAUNCHES,
    };
    ensure!(launches > 0, "at least one launch is needed");
    let settle_seconds = match arguments.get(1) {
        Some(seconds) => seconds.parse().context("settle time must be a number")?,
        None => DEFAULT_SETTLE_SECONDS,
    };

    let mut samples = Vec::with_capacity(launches);
    for _ in 0..launches {
        let output = Command::new(std::env::current_exe()?)
            .args([CHILD_ARGUMENT, &settle_seconds.to_string()])
            .output()?;
        if !output.status.success() {
            bail!("launch failed: {}", String::from_utf8_lossy(&output.stderr));
        }
        let bytes: u64 = String::from_utf8(output.stdout)?.trim().parse()?;
        samples.push(bytes as f64 / (1024.0 * 1024.0));
    }
    samples.sort_by(f64::total_cmp);
    println!(
        "engine RSS after {settle_seconds} s, {launches} launches: median {:.2} MiB, range {:.2} to {:.2} MiB",
        samples[launches / 2],
        samples[0],
        samples[launches - 1],
    );
    Ok(())
}

/// Starts the engine on an empty database and returns the RSS in bytes after `settle`.
fn measure_once(settle: Duration) -> anyhow::Result<u64> {
    let directory = tempfile::tempdir()?;
    let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
    let store = Store::open(directory.path().join("empty.db"), Arc::clone(&secrets))?;
    let (engine, mut events) =
        ShaleEngine::spawn_dedicated(Arc::new(store), secrets, EngineConfig::default())?;

    let deadline = Instant::now() + settle;
    let mut costs_loaded = false;
    while Instant::now() < deadline {
        while let Ok(event) = events.try_recv() {
            costs_loaded |= matches!(event, CoreEvent::CostSummaryUpdated { .. });
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    ensure!(costs_loaded, "the engine did not finish starting");
    let bytes = sample_process_rss_bytes().context("RSS is not available on this system")?;
    engine.shutdown();
    Ok(bytes)
}
