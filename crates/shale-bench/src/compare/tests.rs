use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use crate::hardware::HardwareInfo;
use crate::seed::{DEFAULT_SEED, SeedConfig, SeedPreset, seed_sqlite_database};

use super::harness::{
    StartupWaitParams, TimedCommandOutcome, ready_file_expected, run_command_with_deadline,
    wait_for_startup_readiness,
};
use super::probes::{
    MACOS_WINDOW_PROBE_SCRIPT, WindowProbeOutcome, attempt_drop_os_page_cache,
    check_macos_window_mapped_with_command, macos_window_probe_command,
    parse_macos_window_probe_stdout, query_process_tree_pids,
};
use super::report::format_compare_markdown;
use super::staging::{
    append_path_suffix, build_isolated_launch_spec, inspect_sqlite_counts, prepare_dataset,
    stage_profile_dataset,
};
use super::targets::candidate_paths_for_platform;
use super::{
    AppTargetSpec, CacheDropOutcome, CacheDropPolicy, CompareDataset, CompareReport,
    CompareRunMode, LaunchPhase, ProfileDatasetStatus, ResolvedAppInfo,
};

#[test]
fn candidate_paths_include_windows_exe_and_localappdata() {
    let shale = AppTargetSpec::parse_token("shale");
    let paths = candidate_paths_for_platform(
        &shale,
        Some("C:\\src\\target"),
        Some("C:\\Users\\dev\\AppData\\Local"),
        Some("C:\\Program Files"),
        ".exe",
    );
    assert!(
        paths
            .iter()
            .any(|p| p.ends_with(Path::new("release").join("shale.exe")))
    );
    assert!(
        paths
            .iter()
            .any(|p| { p.ends_with(Path::new("Programs").join("Shale").join("shale.exe")) })
    );

    let cherry = AppTargetSpec::parse_token("cherry-studio");
    let cherry_paths = candidate_paths_for_platform(
        &cherry,
        None,
        Some("C:\\Users\\dev\\AppData\\Local"),
        None,
        ".exe",
    );
    assert!(cherry_paths.iter().any(|p| {
        p.ends_with(
            Path::new("Programs")
                .join("Cherry Studio")
                .join("Cherry Studio.exe"),
        )
    }));
}

#[test]
fn isolated_launch_spec_sets_cross_platform_envs_and_app_profile_flags() {
    let root = Path::new("isolated_profile_root");
    let shale_info = ResolvedAppInfo {
        name: "shale".to_owned(),
        binary_path: PathBuf::from("shale"),
        binary_size_bytes: 1_024,
        version: "shale 0.1.0".to_owned(),
        extra_args: Vec::new(),
    };
    let shale_spec = build_isolated_launch_spec(&shale_info, root, 1);
    assert!(shale_spec.args.iter().any(|a| a == "--db"));
    assert_eq!(shale_spec.shale_db_path, root.join("data").join("shale.db"));
    assert!(
        shale_spec
            .envs
            .iter()
            .any(|(k, v)| k == "LOCALAPPDATA" && v == &root.join("data"))
    );
    assert!(
        shale_spec
            .envs
            .iter()
            .any(|(k, v)| k == "HOME" && v == &root.join("home"))
    );
    assert!(
        shale_spec
            .envs
            .iter()
            .any(|(k, v)| k == "APPDATA" && v == &root.join("config"))
    );

    let cherry_info = ResolvedAppInfo {
        name: "cherry-studio".to_owned(),
        binary_path: PathBuf::from("cherry-studio"),
        binary_size_bytes: 1_024,
        version: "local-binary".to_owned(),
        extra_args: Vec::new(),
    };
    let cherry_spec = build_isolated_launch_spec(&cherry_info, root, 2);
    assert!(
        cherry_spec
            .args
            .iter()
            .any(|a| a.starts_with("--user-data-dir="))
    );
}

#[test]
fn ready_file_expected_recognizes_shale_and_explicit_flag() {
    assert!(ready_file_expected("shale", &[]));
    assert!(ready_file_expected("Shale", &[]));
    assert!(ready_file_expected(
        "custom-app",
        &["--use-SHALE_BENCH_READY_FILE".to_owned()]
    ));
    assert!(!ready_file_expected("cherry-studio", &[]));
    assert!(!ready_file_expected("chatbox", &[]));
}

#[test]
fn dataset_mode_and_cache_drop_parsers_handle_all_valid_and_invalid_inputs() {
    assert_eq!(CompareDataset::parse("none").unwrap(), CompareDataset::None);
    assert_eq!(
        CompareDataset::parse("1k").unwrap(),
        CompareDataset::Preset(SeedPreset::OneK)
    );
    assert_eq!(
        CompareDataset::parse("10k").unwrap(),
        CompareDataset::Preset(SeedPreset::TenK)
    );
    assert_eq!(
        CompareDataset::parse("100k").unwrap(),
        CompareDataset::Preset(SeedPreset::HundredK)
    );
    assert_eq!(
        CompareDataset::parse("custom:120:20").unwrap(),
        CompareDataset::Custom {
            total_messages: 120,
            messages_per_conversation: 20,
        }
    );
    assert_eq!(
        CompareDataset::parse("/tmp/seed_10k.sqlite").unwrap(),
        CompareDataset::ExistingPath(PathBuf::from("/tmp/seed_10k.sqlite"))
    );
    assert!(CompareDataset::parse("").is_err());
    assert!(CompareDataset::parse("custom:0").is_err());

    assert_eq!(CompareRunMode::parse("both").unwrap(), CompareRunMode::Both);
    assert_eq!(CompareRunMode::parse("cold").unwrap(), CompareRunMode::Cold);
    assert_eq!(CompareRunMode::parse("warm").unwrap(), CompareRunMode::Warm);
    assert!(CompareRunMode::parse("invalid").is_err());

    assert_eq!(
        CacheDropPolicy::parse("auto").unwrap(),
        CacheDropPolicy::Auto
    );
    assert_eq!(
        CacheDropPolicy::parse("never").unwrap(),
        CacheDropPolicy::Never
    );
    assert_eq!(
        CacheDropPolicy::parse("require").unwrap(),
        CacheDropPolicy::Require
    );
    assert!(CacheDropPolicy::parse("bogus").is_err());
}

#[test]
fn stage_profile_dataset_populates_shale_db_and_clones_electron_profiles() {
    let prepared = prepare_dataset(
        &CompareDataset::Custom {
            total_messages: 40,
            messages_per_conversation: 10,
        },
        DEFAULT_SEED,
    )
    .expect("prepare custom seeded dataset");
    assert_eq!(prepared.conversations, Some(4));
    assert_eq!(prepared.messages, Some(40));

    // 1. Shale receives a seeded SQLite database at data/shale.db matching --db.
    let shale_root = TempDir::new().expect("shale root");
    let shale_info = ResolvedAppInfo {
        name: "shale".to_owned(),
        binary_path: PathBuf::from("shale"),
        binary_size_bytes: 1_024,
        version: "shale 0.1.0".to_owned(),
        extra_args: Vec::new(),
    };
    let shale_launch = build_isolated_launch_spec(&shale_info, shale_root.path(), 1);
    let shale_staged =
        stage_profile_dataset(&shale_info, &shale_launch, &prepared, &HashMap::new())
            .expect("stage shale profile");
    assert_eq!(shale_staged.status, ProfileDatasetStatus::SeededSqlite);
    assert!(shale_launch.shale_db_path.is_file());
    let (convs, msgs) = inspect_sqlite_counts(&shale_launch.shale_db_path);
    assert_eq!(convs, Some(4));
    assert_eq!(msgs, Some(40));

    // 2. Electron app without --profile gets staged ChatGPT export and honest status.
    let cherry_root = TempDir::new().expect("cherry root");
    let cherry_info = ResolvedAppInfo {
        name: "cherry-studio".to_owned(),
        binary_path: PathBuf::from("cherry-studio"),
        binary_size_bytes: 2_048,
        version: "local-binary".to_owned(),
        extra_args: Vec::new(),
    };
    let cherry_launch = build_isolated_launch_spec(&cherry_info, cherry_root.path(), 1);
    let cherry_staged =
        stage_profile_dataset(&cherry_info, &cherry_launch, &prepared, &HashMap::new())
            .expect("stage cherry profile");
    assert_eq!(
        cherry_staged.status,
        ProfileDatasetStatus::ExportStagedUnimported
    );
    assert!(
        cherry_staged
            .chatgpt_json_path
            .as_ref()
            .is_some_and(|p| p.is_file())
    );

    // 3. Electron app with --profile clones the pre-imported user-data-dir.
    let preimported = TempDir::new().expect("preimported dir");
    fs::create_dir_all(preimported.path().join("IndexedDB")).expect("mkdir");
    fs::write(
        preimported.path().join("IndexedDB").join("corpus.dat"),
        b"imported-10k",
    )
    .expect("write marker");
    let mut profiles = HashMap::new();
    profiles.insert("cherry-studio".to_owned(), preimported.path().to_path_buf());
    let cherry_root_2 = TempDir::new().expect("cherry root 2");
    let cherry_launch_2 = build_isolated_launch_spec(&cherry_info, cherry_root_2.path(), 2);
    let cherry_staged_2 =
        stage_profile_dataset(&cherry_info, &cherry_launch_2, &prepared, &profiles)
            .expect("stage cherry preimported profile");
    assert!(matches!(
        cherry_staged_2.status,
        ProfileDatasetStatus::SeededProfileDir(_)
    ));
    let cloned_marker = cherry_launch_2
        .user_data_dir
        .join("IndexedDB")
        .join("corpus.dat");
    assert_eq!(
        fs::read(&cloned_marker).expect("read cloned marker"),
        b"imported-10k"
    );
}

#[test]
fn cache_drop_never_policy_returns_disabled() {
    let outcome = attempt_drop_os_page_cache(CacheDropPolicy::Never).expect("never policy");
    assert_eq!(outcome, CacheDropOutcome::Disabled);
    assert!(!outcome.is_dropped());
}

#[test]
fn ready_file_expected_always_enabled_for_shale_and_opt_in_for_other_apps() {
    assert!(ready_file_expected("shale", &[]));
    assert!(ready_file_expected("Shale", &[]));
    assert!(ready_file_expected("SHALE", &[]));
    assert!(!ready_file_expected("cherry-studio", &[]));
    assert!(!ready_file_expected(
        "chatbox",
        &["--disable-gpu".to_owned()]
    ));
    assert!(ready_file_expected(
        "cherry-studio",
        &["--use-SHALE_BENCH_READY_FILE".to_owned()]
    ));
}

#[test]
fn prepare_dataset_rejects_non_sqlite_and_invalid_schema_files() {
    let dir = TempDir::new().expect("temp dir");

    // 1. JSON export file must be rejected fast without mutating or creating WAL sidecars.
    let json_path = dir.path().join("seed_10k.json");
    fs::write(&json_path, r#"{"conversations": []}"#).expect("write json");
    let err = prepare_dataset(
        &CompareDataset::ExistingPath(json_path.clone()),
        DEFAULT_SEED,
    )
    .err()
    .expect("non-SQLite JSON file must fail validation");
    assert!(
        err.to_string().contains("not a valid SQLite 3 database"),
        "unexpected error: {err}"
    );
    assert!(!append_path_suffix(&json_path, "-wal").exists());

    // 2. Empty file must also be rejected without creating a SQLite database.
    let empty_path = dir.path().join("empty.sqlite");
    fs::write(&empty_path, b"").expect("write empty");
    let err = prepare_dataset(&CompareDataset::ExistingPath(empty_path), DEFAULT_SEED)
        .err()
        .expect("empty file must fail validation");
    assert!(
        err.to_string().contains("not a valid SQLite 3 database"),
        "unexpected error: {err}"
    );

    // 3. Valid SQLite 3 DB missing Shale's conversations/messages tables must be rejected.
    let wrong_schema_path = dir.path().join("other.sqlite");
    {
        let conn = rusqlite::Connection::open(&wrong_schema_path).expect("open other sqlite");
        conn.execute("CREATE TABLE notes (id INTEGER PRIMARY KEY);", [])
            .expect("create unrelated table");
    }
    let err = prepare_dataset(
        &CompareDataset::ExistingPath(wrong_schema_path),
        DEFAULT_SEED,
    )
    .err()
    .expect("SQLite file without conversations/messages tables must fail validation");
    assert!(
        err.to_string()
            .contains("missing required 'conversations' and/or 'messages' tables"),
        "unexpected error: {err}"
    );

    // 4. Genuine seeded SQLite database succeeds and reports exact counts.
    let valid_dir = TempDir::new().expect("valid dir");
    let valid_sqlite = valid_dir.path().join("seed_40.sqlite");
    let cfg = SeedConfig::custom(DEFAULT_SEED, 40, 10);
    seed_sqlite_database(cfg, &valid_sqlite).expect("seed valid sqlite");
    let prepared = prepare_dataset(&CompareDataset::ExistingPath(valid_sqlite), DEFAULT_SEED)
        .expect("valid seeded sqlite must load");
    assert_eq!(prepared.conversations, Some(4));
    assert_eq!(prepared.messages, Some(40));
}

#[test]
fn markdown_import_protocol_matches_selected_dataset_preset() {
    let make_report = |label: &str, messages: Option<usize>| CompareReport {
        hardware: HardwareInfo {
            timestamp_utc: "2026-12-16T00:00:00Z".to_owned(),
            os: "Linux".to_owned(),
            kernel: "6.8".to_owned(),
            arch: "x86_64".to_owned(),
            cpu_model: "Test CPU".to_owned(),
            logical_cores: 8,
            total_ram_mb: 16_384,
            gpu_and_display: "headless".to_owned(),
            rustc_version: "rustc 1.85.0".to_owned(),
            build_profile: "debug".to_owned(),
        },
        mode: CompareRunMode::Both,
        dataset_label: label.to_owned(),
        dataset_conversations: Some(50),
        dataset_messages: messages,
        cache_drop_policy: CacheDropPolicy::Auto,
        cache_drop_note: "disabled".to_owned(),
        summaries: Vec::new(),
        rows: Vec::new(),
        skipped_apps: Vec::new(),
    };

    let md_1k = format_compare_markdown(&make_report("seed_1k (50 chats, 1000 msgs)", Some(1_000)));
    assert!(md_1k.contains("shale-bench seed --preset 1k --out-dir ./bench-seed"));
    assert!(md_1k.contains("./bench-seed/chatgpt_seed_1k.json"));

    let md_100k = format_compare_markdown(&make_report(
        "seed_100k (2000 chats, 100000 msgs)",
        Some(100_000),
    ));
    assert!(md_100k.contains("shale-bench seed --preset 100k --out-dir ./bench-seed"));
    assert!(md_100k.contains("./bench-seed/chatgpt_seed_100k.json"));
}

/// Ends a test whose helper process never makes progress. No passing test waits for it, and
/// no assertion depends on how quickly a helper starts (`powershell` can take seconds).
const HANG_GUARD: Duration = Duration::from_secs(60);

/// Blocks until `pid_file` holds the complete PID written by a hanging probe helper, which
/// proves that the helper is running.
fn wait_for_helper_pid(pid_file: &Path) -> u32 {
    let started = Instant::now();
    loop {
        // The trailing newline marks the write as complete.
        if let Ok(text) = fs::read_to_string(pid_file)
            && text.ends_with('\n')
        {
            return text.trim().parse().expect("valid probe helper PID");
        }
        assert!(
            started.elapsed() < HANG_GUARD,
            "probe helper never recorded its PID"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

/// Builds a `should_abort` callback that never aborts, but holds the runner's polling loop
/// until the helper is running and `deadline` has passed. The runner then always sees an
/// expired deadline with a live helper, however long the helper took to start.
fn hold_until_helper_runs_past(deadline: Instant, pid_file: &Path) -> impl FnMut() -> bool {
    let mut spawned = false;
    move || {
        // The first call happens before the helper is spawned.
        if std::mem::replace(&mut spawned, true) {
            wait_for_helper_pid(pid_file);
            thread::sleep(deadline.saturating_duration_since(Instant::now()));
        }
        false
    }
}

struct TestChildGuard(Child);

impl Drop for TestChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn test_app_info() -> ResolvedAppInfo {
    ResolvedAppInfo {
        name: "silent-app".to_owned(),
        binary_path: PathBuf::from("silent-app"),
        binary_size_bytes: 0,
        version: "test".to_owned(),
        extra_args: Vec::new(),
    }
}

#[cfg(windows)]
fn escape_ps_single_quoted(value: &str) -> String {
    value.replace('\'', "''")
}

fn spawn_silent_target_child() -> TestChildGuard {
    #[cfg(unix)]
    let mut cmd = {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "exec sleep 120"]);
        cmd
    };
    #[cfg(windows)]
    let mut cmd = {
        let mut cmd = Command::new("powershell");
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep -Seconds 120",
        ]);
        cmd
    };
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn silent target child");
    TestChildGuard(child)
}

fn make_hanging_probe_command(pid_file: &Path) -> Command {
    #[cfg(unix)]
    {
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "printf '%s\\n' \"$$\" > \"$1\"; exec sleep 120",
            "_",
            &pid_file.to_string_lossy(),
        ]);
        cmd
    }
    #[cfg(windows)]
    {
        let escaped = escape_ps_single_quoted(&pid_file.to_string_lossy());
        let script = format!("Set-Content -Path '{escaped}' -Value $PID; Start-Sleep -Seconds 120");
        let mut cmd = Command::new("powershell");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        cmd
    }
}

fn make_fast_output_probe_command(output: &str, exit_code: i32) -> Command {
    #[cfg(unix)]
    {
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "printf '%s' \"$1\"; exit \"$2\"",
            "_",
            output,
            &exit_code.to_string(),
        ]);
        cmd
    }
    #[cfg(windows)]
    {
        let escaped = escape_ps_single_quoted(output);
        let script = format!("Write-Host -NoNewline '{escaped}'; exit {exit_code}");
        let mut cmd = Command::new("powershell");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        cmd
    }
}

fn make_marker_command(marker_file: &Path) -> Command {
    #[cfg(unix)]
    {
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "printf 'ran' > \"$1\"",
            "_",
            &marker_file.to_string_lossy(),
        ]);
        cmd
    }
    #[cfg(windows)]
    {
        let escaped = escape_ps_single_quoted(&marker_file.to_string_lossy());
        let script = format!("Set-Content -Path '{escaped}' -Value 'ran'");
        let mut cmd = Command::new("powershell");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        cmd
    }
}

fn make_large_stdout_command() -> Command {
    #[cfg(unix)]
    {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "dd if=/dev/zero bs=1024 count=130 2>/dev/null"]);
        cmd
    }
    #[cfg(windows)]
    {
        let mut cmd = Command::new("powershell");
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[Console]::Out.Write(('x' * 133120))",
        ]);
        cmd
    }
}

fn process_is_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(windows)]
    {
        let script = format!(
            "if (Get-Process -Id {pid} -ErrorAction SilentlyContinue) {{ exit 0 }} else {{ exit 1 }}"
        );
        Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

#[test]
fn macos_window_probe_command_targets_osascript_system_events() {
    let cmd = macos_window_probe_command();
    assert_eq!(cmd.get_program(), std::ffi::OsStr::new("osascript"));
    let args: Vec<_> = cmd.get_args().collect();
    assert_eq!(args.len(), 2);
    assert_eq!(args[0], std::ffi::OsStr::new("-e"));
    assert_eq!(args[1], std::ffi::OsStr::new(MACOS_WINDOW_PROBE_SCRIPT));
}

#[test]
fn parse_macos_window_probe_stdout_matches_exact_pids() {
    assert_eq!(
        parse_macos_window_probe_stdout(b"100, 200, 300\n", &[200]),
        WindowProbeOutcome::Mapped("macos-window-mapped")
    );
    assert_eq!(
        parse_macos_window_probe_stdout(b"1200, 2001\n", &[200]),
        WindowProbeOutcome::NotMapped
    );
    assert_eq!(
        parse_macos_window_probe_stdout(b"", &[200]),
        WindowProbeOutcome::NotMapped
    );
    assert_eq!(
        parse_macos_window_probe_stdout(b"not-a-pid", &[200]),
        WindowProbeOutcome::NotMapped
    );
}

#[test]
fn run_command_with_deadline_kills_and_reaps_hung_subprocess() {
    let dir = TempDir::new().expect("tempdir");
    let pid_file = dir.path().join("hung_probe.pid");
    let mut cmd = make_hanging_probe_command(&pid_file);

    let deadline = Instant::now() + Duration::from_millis(250);
    let mut hold = hold_until_helper_runs_past(deadline, &pid_file);
    let outcome = run_command_with_deadline(&mut cmd, deadline, &mut hold);

    assert!(
        matches!(outcome, TimedCommandOutcome::TimedOut),
        "expected TimedOut for hung subprocess, got {outcome:?}"
    );
    let probe_pid = wait_for_helper_pid(&pid_file);
    assert!(
        !process_is_alive(probe_pid),
        "timed-out probe helper PID {probe_pid} must be killed and reaped before returning"
    );
}

#[test]
fn process_tree_lookup_honors_deadline_and_reaps_hung_query() {
    let dir = TempDir::new().expect("tempdir");
    let pid_file = dir.path().join("hung_query.pid");
    let marker_file = dir.path().join("second_query_ran.txt");
    let queries = vec![
        make_hanging_probe_command(&pid_file),
        make_marker_command(&marker_file),
    ];

    let deadline = Instant::now() + Duration::from_millis(250);
    let mut hold = hold_until_helper_runs_past(deadline, &pid_file);
    let result = query_process_tree_pids(10, queries, deadline, &mut hold);

    assert_eq!(result, Err(WindowProbeOutcome::TimedOut));
    assert!(!process_is_alive(wait_for_helper_pid(&pid_file)));
    assert!(
        !marker_file.exists(),
        "an expired deadline must not start the fallback query"
    );
}

#[test]
fn process_tree_lookup_aborts_hung_query() {
    let dir = TempDir::new().expect("tempdir");
    let pid_file = dir.path().join("aborted_query.pid");
    let mut spawned = false;
    let mut abort_once_running = || {
        let running = std::mem::replace(&mut spawned, true);
        if running {
            wait_for_helper_pid(&pid_file);
        }
        running
    };

    let result = query_process_tree_pids(
        10,
        vec![make_hanging_probe_command(&pid_file)],
        Instant::now() + HANG_GUARD * 2,
        &mut abort_once_running,
    );

    assert_eq!(result, Err(WindowProbeOutcome::Aborted));
    assert!(!process_is_alive(wait_for_helper_pid(&pid_file)));
}

#[test]
fn process_tree_lookup_falls_back_when_queries_are_unusable() {
    let dir = TempDir::new().expect("tempdir");
    let missing = || Command::new(dir.path().join("nonexistent-query"));
    let deadline = Instant::now() + HANG_GUARD;

    let table = make_fast_output_probe_command("10 1 5\n11 10 5\n20 1 5", 0);
    assert_eq!(
        query_process_tree_pids(10, vec![missing(), table], deadline, &mut || false),
        Ok(vec![10, 11])
    );
    assert_eq!(
        query_process_tree_pids(10, vec![missing()], deadline, &mut || false),
        Ok(vec![10])
    );
}

#[test]
fn run_command_with_deadline_skips_spawn_when_deadline_already_expired() {
    let dir = TempDir::new().expect("tempdir");
    let marker_file = dir.path().join("should_not_exist.txt");
    let mut cmd = make_marker_command(&marker_file);

    let outcome = run_command_with_deadline(&mut cmd, Instant::now(), &mut || false);
    assert!(matches!(outcome, TimedCommandOutcome::TimedOut));
    assert!(
        !marker_file.exists(),
        "expired deadline must not spawn probe helper"
    );
}

#[test]
fn run_command_with_deadline_handles_large_stdout_without_pipe_deadlock() {
    let mut cmd = make_large_stdout_command();
    let deadline = Instant::now() + HANG_GUARD;
    match run_command_with_deadline(&mut cmd, deadline, &mut || false) {
        TimedCommandOutcome::Completed { status, stdout } => {
            assert!(status.success(), "expected exit 0, got {status}");
            assert!(
                stdout.len() >= 131_072,
                "expected >= 128 KiB stdout without pipe deadlock, got {} bytes",
                stdout.len()
            );
        }
        other => panic!("expected Completed for large stdout command, got {other:?}"),
    }
}

#[test]
fn macos_window_probe_enforces_startup_deadline_and_reaps_stuck_helper() {
    let dir = TempDir::new().expect("tempdir");
    let ready_file = dir.path().join("ready.txt");
    let pid_file = dir.path().join("stuck_osascript.pid");
    let app = test_app_info();
    let mut target = spawn_silent_target_child();

    let t0 = Instant::now();
    let mut probe_calls = 0usize;
    let result = wait_for_startup_readiness(
        &mut target.0,
        |root_pid, deadline, should_abort| {
            probe_calls += 1;
            let mut cmd = make_hanging_probe_command(&pid_file);
            check_macos_window_mapped_with_command(&mut cmd, &[root_pid], deadline, should_abort)
        },
        StartupWaitParams {
            app: &app,
            phase: LaunchPhase::Cold,
            run_index: 1,
            ready_file: &ready_file,
            t0,
            timeout: Duration::from_millis(120),
            window_probe_enabled: true,
            window_probe_interval: Duration::from_millis(15),
        },
    )
    .expect("startup wait should complete cleanly on probe timeout");
    let elapsed = t0.elapsed();

    assert_eq!(
        result.startup_ms, None,
        "must not fabricate startup_ms when probe times out at startup deadline"
    );
    assert_eq!(result.readiness_signal, "unverified-timeout");
    assert_eq!(
        probe_calls, 1,
        "should invoke probe once and exit immediately once startup deadline expires"
    );
    assert!(
        elapsed < Duration::from_secs(3),
        "120 ms startup deadline with stuck probe took {elapsed:?}"
    );
    if let Ok(pid_text) = fs::read_to_string(&pid_file)
        && let Ok(probe_pid) = pid_text.trim().parse::<u32>()
    {
        assert!(
            !process_is_alive(probe_pid),
            "stuck probe helper PID {probe_pid} must be killed and reaped at startup deadline"
        );
    }
}

#[test]
fn macos_window_probe_succeeds_when_target_pid_is_mapped() {
    let dir = TempDir::new().expect("tempdir");
    let ready_file = dir.path().join("ready.txt");
    let app = test_app_info();
    let mut target = spawn_silent_target_child();

    let t0 = Instant::now();
    let mut probe_calls = 0usize;
    let result = wait_for_startup_readiness(
        &mut target.0,
        |root_pid, deadline, should_abort| {
            probe_calls += 1;
            let mut cmd = if probe_calls == 1 {
                make_fast_output_probe_command("42, 999999", 0)
            } else {
                make_fast_output_probe_command(&format!("42, {root_pid}, 999999"), 0)
            };
            check_macos_window_mapped_with_command(&mut cmd, &[root_pid], deadline, should_abort)
        },
        StartupWaitParams {
            app: &app,
            phase: LaunchPhase::Cold,
            run_index: 1,
            ready_file: &ready_file,
            t0,
            timeout: HANG_GUARD,
            window_probe_enabled: true,
            window_probe_interval: Duration::from_millis(10),
        },
    )
    .expect("startup wait should detect mapped window");
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;

    assert_eq!(probe_calls, 2);
    assert_eq!(result.readiness_signal, "macos-window-mapped");
    assert!(
        result
            .startup_ms
            .is_some_and(|ms| ms > 0.0 && ms <= elapsed_ms),
        "startup_ms must be measured within the {elapsed_ms} ms wait: {:?}",
        result.startup_ms
    );
}

#[test]
fn macos_window_probe_disables_probing_when_helper_is_unavailable() {
    let dir = TempDir::new().expect("tempdir");
    let ready_file = dir.path().join("ready.txt");
    let missing_bin = dir.path().join("nonexistent-osascript-helper");
    let app = test_app_info();
    let mut target = spawn_silent_target_child();

    let t0 = Instant::now();
    let mut probe_calls = 0usize;
    let result = wait_for_startup_readiness(
        &mut target.0,
        |root_pid, deadline, should_abort| {
            probe_calls += 1;
            let mut cmd = Command::new(&missing_bin);
            check_macos_window_mapped_with_command(&mut cmd, &[root_pid], deadline, should_abort)
        },
        StartupWaitParams {
            app: &app,
            phase: LaunchPhase::Cold,
            run_index: 1,
            ready_file: &ready_file,
            t0,
            timeout: Duration::from_millis(100),
            window_probe_enabled: true,
            window_probe_interval: Duration::from_millis(15),
        },
    )
    .expect("startup wait should tolerate unavailable probe helper");
    let elapsed = t0.elapsed();

    assert_eq!(
        probe_calls, 1,
        "unavailable probe must disable further window probing for the run"
    );
    assert_eq!(result.startup_ms, None);
    assert_eq!(result.readiness_signal, "unverified-timeout");
    assert!(
        elapsed < Duration::from_secs(3),
        "unavailable probe startup wait took {elapsed:?}"
    );
}

#[test]
fn macos_window_probe_aborts_stuck_helper_when_ready_file_appears() {
    let dir = TempDir::new().expect("tempdir");
    let ready_file = dir.path().join("ready.txt");
    let pid_file = dir.path().join("aborted_probe.pid");
    let app = test_app_info();
    let mut target = spawn_silent_target_child();

    // Signal readiness only once the stuck helper is known to be running.
    let ready_writer_path = ready_file.clone();
    let writer_pid_file = pid_file.clone();
    let writer = thread::spawn(move || {
        let probe_pid = wait_for_helper_pid(&writer_pid_file);
        let ready_at = Instant::now();
        fs::write(&ready_writer_path, "ready\n").expect("write ready file");
        (probe_pid, ready_at)
    });

    let t0 = Instant::now();
    let result = wait_for_startup_readiness(
        &mut target.0,
        |root_pid, deadline, should_abort| {
            let mut cmd = make_hanging_probe_command(&pid_file);
            check_macos_window_mapped_with_command(&mut cmd, &[root_pid], deadline, should_abort)
        },
        StartupWaitParams {
            app: &app,
            phase: LaunchPhase::Cold,
            run_index: 1,
            ready_file: &ready_file,
            t0,
            timeout: HANG_GUARD * 2,
            window_probe_enabled: true,
            window_probe_interval: Duration::from_millis(10),
        },
    )
    .expect("ready file should abort stuck probe cleanly");
    let returned_at = Instant::now();
    let (probe_pid, ready_at) = writer.join().expect("ready file writer");

    assert_eq!(result.readiness_signal, "ready-file-signal");
    let ready_ms = ready_at.saturating_duration_since(t0).as_secs_f64() * 1_000.0;
    assert!(
        result.startup_ms.is_some_and(|ms| ms >= ready_ms),
        "startup_ms {:?} must not precede the ready file at {ready_ms} ms",
        result.startup_ms
    );
    let abort_latency = returned_at.saturating_duration_since(ready_at);
    assert!(
        abort_latency < Duration::from_secs(3),
        "ready file did not abort stuck probe promptly: {abort_latency:?}"
    );
    assert!(
        !process_is_alive(probe_pid),
        "aborted probe helper PID {probe_pid} must be killed and reaped"
    );
}
