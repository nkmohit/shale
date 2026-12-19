use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use crate::hardware::HardwareInfo;
use crate::seed::{DEFAULT_SEED, SeedConfig, SeedPreset, seed_sqlite_database};

use super::probes::ready_file_expected;
use super::staging::{
    append_path_suffix, inspect_sqlite_counts, prepare_dataset, stage_profile_dataset,
};
use super::*;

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
