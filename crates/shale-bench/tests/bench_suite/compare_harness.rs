use super::*;

#[cfg(unix)]
#[test]
fn compare_harness_sums_multiprocess_tree_rss_pss_and_emits_exact_csv_schema() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().expect("tempdir");
    let helper_path = dir.path().join("mock_electron_tree.py");

    // Helper spawns 2 child processes; parent + both children each fault 4 MiB of physical RAM
    // so the process tree has 3 live processes and > 12 MiB of summed physical pages.
    let script = r#"#!/usr/bin/env python3
import os
import signal
import subprocess
import sys
import time

if len(sys.argv) > 1 and sys.argv[1] == "--worker":
    buf = bytearray(b"\x5A" * (4 * 1024 * 1024))
    while True:
        time.sleep(0.2)

children = [
    subprocess.Popen([sys.executable, __file__, "--worker"]),
    subprocess.Popen([sys.executable, __file__, "--worker"]),
]
parent_buf = bytearray(b"\xA5" * (4 * 1024 * 1024))

def handle_term(signum, frame):
    for c in children:
        try:
            c.terminate()
        except Exception:
            pass
    sys.exit(0)

signal.signal(signal.SIGTERM, handle_term)
time.sleep(0.03)

ready_file = os.environ.get("SHALE_BENCH_READY_FILE")
if ready_file:
    with open(ready_file, "w", encoding="utf-8") as f:
        f.write("ready\n")

while True:
    time.sleep(0.2)
"#;

    fs::write(&helper_path, script).expect("write helper script");
    let mut perms = fs::metadata(&helper_path).expect("metadata").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&helper_path, perms).expect("chmod +x");

    let cfg = CompareConfig {
        apps: vec![
            AppTargetSpec {
                name: "tree-helper".to_owned(),
                binary_override: Some(helper_path),
                extra_args: vec!["--use-SHALE_BENCH_READY_FILE".to_owned()],
            },
            AppTargetSpec {
                name: "nonexistent-desktop-client".to_owned(),
                binary_override: None,
                extra_args: Vec::new(),
            },
        ],
        runs: 3,
        settle_ms: 80,
        startup_timeout_ms: 5_000,
        mode: CompareRunMode::Cold,
        dataset: CompareDataset::None,
        cache_drop: CacheDropPolicy::Never,
        strict: false,
        ..CompareConfig::default()
    };

    let report = run_comparison(&cfg).expect("run comparison");
    assert_eq!(report.summaries.len(), 1);
    assert_eq!(report.summaries[0].runs, 3);
    assert_eq!(report.summaries[0].verified_startup_runs, 3);
    assert!(report.summaries[0].startup_ms.is_some());
    assert_eq!(report.rows.len(), 3);
    assert_eq!(report.skipped_apps.len(), 1);
    assert_eq!(report.skipped_apps[0].0, "nonexistent-desktop-client");

    for (idx, row) in report.rows.iter().enumerate() {
        assert_eq!(row.run_index, idx + 1);
        assert!(row.startup_ms.is_some_and(|ms| ms > 0.0));
        assert!(
            row.process_count >= 3,
            "expected parent + 2 worker processes (>= 3), got {}",
            row.process_count
        );
        assert!(
            row.tree_rss_kb >= 12_000,
            "expected multi-process tree RSS >= 12,000 KiB, got {} KiB",
            row.tree_rss_kb
        );
        if cfg!(target_os = "linux") {
            let pss = row
                .tree_pss_kb
                .expect("Linux /proc/<pid>/smaps_rollup should yield PSS");
            assert!(pss > 0);
            assert!(
                pss <= row.tree_rss_kb,
                "PSS ({pss} KiB) should not exceed raw VmRSS ({} KiB) when pages are shared",
                row.tree_rss_kb
            );
        }
        assert!(row.notes.contains("ready-file-signal"));
    }

    let csv = format_compare_csv(&report);
    let mut lines = csv.lines();
    assert_eq!(lines.next(), Some(COMPARE_CSV_HEADER));
    assert_eq!(lines.count(), 3);

    let md = format_compare_markdown(&report);
    assert!(md.contains("tree-helper"));
    assert!(md.contains("nonexistent-desktop-client"));
}

#[cfg(windows)]
#[test]
fn compare_harness_sums_multiprocess_tree_rss_on_windows() {
    let dir = TempDir::new().expect("tempdir");
    let helper_script = dir.path().join("mock_tree.ps1");

    let script = r#"
param([switch]$Worker, [string]$Mode = "")
if ($Worker) {
    $buf = New-Object byte[] (4 * 1024 * 1024)
    $buf[0] = 0x5A
    $buf[$buf.Length - 1] = 0x5A
    Start-Sleep -Seconds 30
    exit 0
}
$p1 = Start-Process -NoNewWindow -PassThru powershell -ArgumentList "-NoProfile","-NonInteractive","-File",$PSCommandPath,"-Worker"
$p2 = Start-Process -NoNewWindow -PassThru powershell -ArgumentList "-NoProfile","-NonInteractive","-File",$PSCommandPath,"-Worker"
$parentBuf = New-Object byte[] (4 * 1024 * 1024)
$parentBuf[0] = 0xA5
Start-Sleep -Milliseconds 300
if ($env:SHALE_BENCH_READY_FILE) {
    Set-Content -Path $env:SHALE_BENCH_READY_FILE -Value "ready"
}
Start-Sleep -Seconds 30
"#;
    fs::write(&helper_script, script).expect("write powershell helper");

    let ps_exe = std::env::var_os("SystemRoot")
        .map(std::path::PathBuf::from)
        .map(|root| {
            root.join("System32")
                .join("WindowsPowerShell")
                .join("v1.0")
                .join("powershell.exe")
        })
        .expect("SystemRoot");

    let cfg = CompareConfig {
        apps: vec![AppTargetSpec {
            name: "win-tree-helper".to_owned(),
            binary_override: Some(ps_exe),
            extra_args: vec![
                "-NoProfile".to_owned(),
                "-NonInteractive".to_owned(),
                "-File".to_owned(),
                helper_script.to_string_lossy().into_owned(),
                "-Mode".to_owned(),
                "SHALE_BENCH_READY_FILE".to_owned(),
            ],
        }],
        runs: 1,
        settle_ms: 400,
        startup_timeout_ms: 15_000,
        mode: CompareRunMode::Cold,
        dataset: CompareDataset::None,
        cache_drop: CacheDropPolicy::Never,
        strict: true,
        ..CompareConfig::default()
    };

    let report = run_comparison(&cfg).expect("run windows comparison");
    assert_eq!(report.rows.len(), 1);
    let row = &report.rows[0];
    assert!(row.startup_ms.is_some());
    assert!(row.notes.contains("ready-file-signal"));
    assert!(
        row.process_count >= 3,
        "expected parent + 2 PowerShell worker processes, got {}",
        row.process_count
    );
    assert!(row.tree_rss_kb > 0);

    let csv = format_compare_csv(&report);
    let mut lines = csv.lines();
    assert_eq!(lines.next(), Some(COMPARE_CSV_HEADER));
    assert_eq!(lines.count(), 1);

    let md = format_compare_markdown(&report);
    assert!(md.contains("win-tree-helper"));
}

#[cfg(unix)]
#[test]
fn compare_harness_marks_unverified_timeout_instead_of_fabricating_startup() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().expect("tempdir");
    let helper_path = dir.path().join("silent_no_window.py");
    let script = "#!/usr/bin/env python3\nimport time\nwhile True:\n    time.sleep(0.1)\n";
    fs::write(&helper_path, script).expect("write silent helper");
    let mut perms = fs::metadata(&helper_path).expect("metadata").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&helper_path, perms).expect("chmod +x");

    let cfg = CompareConfig {
        apps: vec![AppTargetSpec {
            name: "silent-app".to_owned(),
            binary_override: Some(helper_path),
            extra_args: Vec::new(),
        }],
        runs: 1,
        settle_ms: 40,
        startup_timeout_ms: 120,
        mode: CompareRunMode::Cold,
        dataset: CompareDataset::None,
        cache_drop: CacheDropPolicy::Never,
        strict: true,
        ..CompareConfig::default()
    };

    let started = std::time::Instant::now();
    let report = run_comparison(&cfg).expect("run comparison on silent process");
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "silent-app comparison with 120 ms startup timeout took {elapsed:?}; native window probe must not outlive startup deadline"
    );
    assert_eq!(report.rows.len(), 1);
    let row = &report.rows[0];
    assert_eq!(
        row.startup_ms, None,
        "must not fabricate a ~50 ms startup timing when neither ready file nor mapped window appeared"
    );
    assert!(
        row.notes.contains("signal=unverified-timeout"),
        "unexpected notes: {}",
        row.notes
    );
    assert!(row.tree_rss_kb > 0);
    assert!(row.process_count >= 1);

    assert_eq!(report.summaries[0].verified_startup_runs, 0);
    assert_eq!(report.summaries[0].startup_ms, None);

    let md = format_compare_markdown(&report);
    assert!(md.contains("unverified"));

    let csv = format_compare_csv(&report);
    let data_line = csv.lines().nth(1).expect("csv row");
    let cols: Vec<&str> = data_line.split(',').collect();
    assert_eq!(cols.len(), 13);
    assert_eq!(
        cols[8], "",
        "startup_ms CSV column must be empty when unverified"
    );
}

#[cfg(unix)]
#[test]
fn compare_harness_uses_shale_ready_file_and_isolated_db_without_extra_args() {
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().expect("tempdir");
    let mock_shale = dir.path().join("mock_shale.py");
    let script = r#"#!/usr/bin/env python3
import os
import sys
import time

if "--version" in sys.argv:
    print("shale 0.1.0-mock")
    sys.exit(0)

if "--db" not in sys.argv:
    sys.exit(3)

db_idx = sys.argv.index("--db")
if db_idx + 1 >= len(sys.argv) or not sys.argv[db_idx + 1].endswith("shale.db"):
    sys.exit(4)

ready_file = os.environ.get("SHALE_BENCH_READY_FILE")
if not ready_file:
    sys.exit(5)

time.sleep(0.02)
with open(ready_file, "w", encoding="utf-8") as f:
    f.write("ready\n")

while True:
    time.sleep(0.1)
"#;
    fs::write(&mock_shale, script).expect("write mock shale");
    let mut perms = fs::metadata(&mock_shale).expect("metadata").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&mock_shale, perms).expect("chmod +x");

    let cfg = CompareConfig {
        apps: vec![AppTargetSpec {
            name: "shale".to_owned(),
            binary_override: Some(mock_shale),
            extra_args: Vec::new(),
        }],
        runs: 2,
        settle_ms: 40,
        startup_timeout_ms: 5_000,
        mode: CompareRunMode::Cold,
        dataset: CompareDataset::None,
        seed: DEFAULT_SEED,
        cache_drop: CacheDropPolicy::Never,
        app_profiles: HashMap::new(),
        strict: true,
    };

    let report = run_comparison(&cfg).expect("run shale comparison");
    assert_eq!(report.summaries.len(), 1);
    assert_eq!(report.summaries[0].verified_startup_runs, 2);
    assert_eq!(report.summaries[0].info.version, "shale 0.1.0-mock");
    assert_eq!(report.rows.len(), 2);
    for row in &report.rows {
        assert!(row.startup_ms.is_some_and(|ms| ms >= 15.0));
        assert!(
            row.notes.contains("signal=ready-file-signal"),
            "expected ready-file-signal, got: {}",
            row.notes
        );
    }
}

#[cfg(unix)]
#[test]
fn compare_harness_loads_seeded_profiles_and_reports_cold_vs_warm_side_by_side() {
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().expect("tempdir");

    // 1. Mock Shale binary: verifies `--db <path>` points to a real seeded SQLite DB with 60
    //    messages (not empty), verifies warm runs reuse the same DB path across runs while cold
    //    runs get distinct directories, and writes `SHALE_BENCH_READY_FILE`.
    let shale_mock = dir.path().join("mock_shale.py");
    let launch_log = dir.path().join("shale_launch_log.txt");
    let shale_script = format!(
        r#"#!/usr/bin/env python3
import os
import sqlite3
import sys
import time

args = sys.argv[1:]
db_path = None
for i, arg in enumerate(args):
    if arg == "--db" and i + 1 < len(args):
        db_path = args[i + 1]
    elif arg.startswith("--db="):
        db_path = arg.split("=", 1)[1]

if not db_path or not os.path.isfile(db_path):
    sys.exit(11)

conn = sqlite3.connect(db_path)
msg_count = conn.execute("SELECT COUNT(*) FROM messages").fetchone()[0]
conn.close()
if msg_count != 60:
    sys.exit(12)

phase = os.environ.get("SHALE_BENCH_PHASE", "")
if phase not in ("cold", "warm"):
    sys.exit(13)

# Record a warm-run marker inside the DB directory so we can verify cold isolation vs warm reuse.
marker = os.path.join(os.path.dirname(db_path), "launch_count.txt")
count = 0
if os.path.isfile(marker):
    with open(marker, "r", encoding="utf-8") as f:
        count = int(f.read().strip() or "0")
if phase == "cold" and count != 0:
    sys.exit(14)
with open(marker, "w", encoding="utf-8") as f:
    f.write(str(count + 1))
with open({launch_log:?}, "a", encoding="utf-8") as f:
    f.write(f"{{phase}}:{{count}}\n")

ready_file = os.environ.get("SHALE_BENCH_READY_FILE")
if ready_file:
    with open(ready_file, "w", encoding="utf-8") as f:
        f.write("ready\n")

while True:
    time.sleep(0.1)
"#,
        launch_log = launch_log.to_string_lossy()
    );
    fs::write(&shale_mock, shale_script).expect("write mock shale");
    let mut perms = fs::metadata(&shale_mock).expect("metadata").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&shale_mock, perms).expect("chmod +x");

    // 2. Mock Electron app (`cherry-studio`): verifies `--user-data-dir=...` contains the cloned
    //    pre-imported profile data AND `SHALE_BENCH_DATASET_CHATGPT_JSON` exists.
    let preimported_profile = dir.path().join("cherry_preimported");
    fs::create_dir_all(preimported_profile.join("IndexedDB")).expect("create preimported dir");
    fs::write(
        preimported_profile.join("IndexedDB").join("corpus.bin"),
        b"seeded-60-msgs",
    )
    .expect("write preimported file");

    let electron_mock = dir.path().join("mock_cherry.py");
    let electron_script = r#"#!/usr/bin/env python3
import os
import sys
import time

user_data = None
for arg in sys.argv[1:]:
    if arg.startswith("--user-data-dir="):
        user_data = arg.split("=", 1)[1]

if not user_data:
    sys.exit(21)

marker = os.path.join(user_data, "IndexedDB", "corpus.bin")
if not os.path.isfile(marker):
    sys.exit(22)

cg_export = os.environ.get("SHALE_BENCH_DATASET_CHATGPT_JSON", "")
if not cg_export or not os.path.isfile(cg_export):
    sys.exit(23)

ready_file = os.environ.get("SHALE_BENCH_READY_FILE")
if ready_file:
    with open(ready_file, "w", encoding="utf-8") as f:
        f.write("ready\n")

while True:
    time.sleep(0.1)
"#;
    fs::write(&electron_mock, electron_script).expect("write mock electron");
    let mut e_perms = fs::metadata(&electron_mock)
        .expect("metadata")
        .permissions();
    e_perms.set_mode(0o755);
    fs::set_permissions(&electron_mock, e_perms).expect("chmod +x");

    let mut app_profiles = HashMap::new();
    app_profiles.insert("cherry-studio".to_owned(), preimported_profile);

    let cfg = CompareConfig {
        apps: vec![
            AppTargetSpec {
                name: "shale".to_owned(),
                binary_override: Some(shale_mock),
                extra_args: Vec::new(),
            },
            AppTargetSpec {
                name: "cherry-studio".to_owned(),
                binary_override: Some(electron_mock),
                extra_args: vec!["--use-SHALE_BENCH_READY_FILE".to_owned()],
            },
        ],
        runs: 2,
        settle_ms: 40,
        startup_timeout_ms: 5_000,
        mode: CompareRunMode::Both,
        dataset: CompareDataset::Custom {
            total_messages: 60,
            messages_per_conversation: 15,
        },
        seed: DEFAULT_SEED,
        cache_drop: CacheDropPolicy::Auto,
        app_profiles,
        strict: true,
    };

    let report = run_comparison(&cfg).expect("run seeded cold+warm comparison");
    let observed_launches: Vec<String> = fs::read_to_string(&launch_log)
        .expect("read shale launch log")
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        observed_launches,
        vec!["cold:0", "cold:0", "warm:0", "warm:1"],
        "cold runs must use fresh isolated profiles (count=0) and warm runs must reuse the profile (count increments)"
    );
    assert_eq!(report.mode, CompareRunMode::Both);
    assert_eq!(report.dataset_conversations, Some(4));
    assert_eq!(report.dataset_messages, Some(60));
    assert_eq!(report.summaries.len(), 2);
    assert_eq!(report.rows.len(), 8); // 2 apps * 2 phases * 2 runs

    let shale_sum = &report.summaries[0];
    assert_eq!(shale_sum.info.name, "shale");
    assert_eq!(shale_sum.dataset_status, ProfileDatasetStatus::SeededSqlite);
    assert_eq!(shale_sum.runs, 4);
    assert_eq!(shale_sum.verified_startup_runs, 4);
    let shale_cold = shale_sum.cold.as_ref().expect("shale cold stats");
    let shale_warm = shale_sum.warm.as_ref().expect("shale warm stats");
    assert_eq!(shale_cold.phase, LaunchPhase::Cold);
    assert_eq!(shale_warm.phase, LaunchPhase::Warm);
    assert_eq!(shale_cold.runs, 2);
    assert_eq!(shale_warm.runs, 2);
    assert!(shale_cold.startup_ms.is_some());
    assert!(shale_warm.startup_ms.is_some());

    let cherry_sum = &report.summaries[1];
    assert_eq!(cherry_sum.info.name, "cherry-studio");
    assert!(matches!(
        cherry_sum.dataset_status,
        ProfileDatasetStatus::SeededProfileDir(_)
    ));
    assert!(cherry_sum.cold.is_some());
    assert!(cherry_sum.warm.is_some());

    // Verify CSV preserves the exact 13-column schema and encodes phase + dataset in notes.
    let csv = format_compare_csv(&report);
    let csv_lines: Vec<&str> = csv.lines().collect();
    assert_eq!(csv_lines.first().copied(), Some(COMPARE_CSV_HEADER));
    assert_eq!(csv_lines.len(), 9); // header + 8 rows
    assert!(csv.contains("phase=cold;"));
    assert!(csv.contains("phase=warm;"));
    assert!(csv.contains("dataset=seeded-sqlite;"));
    assert!(csv.contains("dataset=seeded-profile-dir;"));

    // Verify Markdown reports side-by-side Cold vs Warm columns, dataset metadata, and import guide.
    let md = format_compare_markdown(&report);
    assert!(md.contains("Side-by-Side Cold vs Warm Summary"));
    assert!(md.contains("Cold Startup p50 / p95 (ms)"));
    assert!(md.contains("Warm Startup p50 / p95 (ms)"));
    assert!(md.contains("60 msgs"));
    assert!(md.contains("OS Page-Cache Drop"));
    assert!(md.contains("Seeded Dataset & Electron App Import Protocol"));
    assert!(md.contains("seeded SQLite"));
    assert!(md.contains("pre-imported profile"));
}
