//! Prepares the dataset and an isolated profile for each run.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use tempfile::TempDir;

use crate::seed::{
    SeedConfig, export_chatgpt_json, export_portable_json, open_configured_sqlite,
    seed_sqlite_database,
};

use super::{CompareDataset, IsolatedLaunchSpec, ProfileDatasetStatus, ResolvedAppInfo};

/// Materialized template dataset artifacts shared (read-only) across all runs in a comparison.
pub(super) struct PreparedDataset {
    _temp_workspace: Option<TempDir>,
    pub(super) label: String,
    pub(super) conversations: Option<usize>,
    pub(super) messages: Option<usize>,
    pub(super) sqlite_path: Option<PathBuf>,
    pub(super) portable_json_path: Option<PathBuf>,
    pub(super) chatgpt_json_path: Option<PathBuf>,
}

/// Staged dataset paths inside one profile directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StagedProfileFiles {
    pub(super) status: ProfileDatasetStatus,
    pub(super) sqlite_path: Option<PathBuf>,
    pub(super) portable_json_path: Option<PathBuf>,
    pub(super) chatgpt_json_path: Option<PathBuf>,
}

/// Builds cross-platform isolated directories, environment variables, and app-specific profile flags
/// (`--db` for Shale, `--user-data-dir` for Electron apps) for a comparison run.
#[must_use]
pub fn build_isolated_launch_spec(
    app: &ResolvedAppInfo,
    profile_root: &Path,
    run_index: usize,
) -> IsolatedLaunchSpec {
    let home_dir = profile_root.join("home");
    let cfg_dir = profile_root.join("config");
    let data_dir = profile_root.join("data");
    let cache_dir = profile_root.join("cache");
    let user_data_dir = profile_root.join("electron-user-data");
    let seed_export_dir = profile_root.join("seed-export");
    let shale_db_path = data_dir.join("shale.db");
    let ready_file = profile_root.join(format!("ready_run_{run_index}.flag"));

    let mut args = Vec::with_capacity(app.extra_args.len() + 2);
    let lower_name = app.name.to_ascii_lowercase();

    if lower_name == "shale" {
        let has_db_arg = app
            .extra_args
            .iter()
            .any(|a| a == "--db" || a.starts_with("--db="));
        if !has_db_arg {
            args.push("--db".to_owned());
            args.push(shale_db_path.to_string_lossy().into_owned());
        }
    } else if is_electron_target(&lower_name) {
        let has_user_data_dir = app
            .extra_args
            .iter()
            .any(|a| a == "--user-data-dir" || a.starts_with("--user-data-dir="));
        if !has_user_data_dir {
            args.push(format!("--user-data-dir={}", user_data_dir.display()));
        }
    }
    args.extend(app.extra_args.iter().cloned());

    let envs = vec![
        ("HOME".to_owned(), home_dir.clone()),
        ("XDG_CONFIG_HOME".to_owned(), cfg_dir.clone()),
        ("XDG_DATA_HOME".to_owned(), data_dir.clone()),
        ("XDG_CACHE_HOME".to_owned(), cache_dir.clone()),
        ("APPDATA".to_owned(), cfg_dir.clone()),
        ("LOCALAPPDATA".to_owned(), data_dir.clone()),
        ("USERPROFILE".to_owned(), home_dir.clone()),
        ("SHALE_BENCH_READY_FILE".to_owned(), ready_file.clone()),
    ];

    IsolatedLaunchSpec {
        args,
        envs,
        ready_file,
        home_dir,
        cfg_dir,
        data_dir,
        cache_dir,
        user_data_dir,
        seed_export_dir,
        shale_db_path,
    }
}

fn is_electron_target(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "cherry-studio" | "cherrystudio" | "chatbox" | "electron" | "chatgpt" | "claude"
    )
}

pub(super) fn prepare_dataset(dataset: &CompareDataset, seed: u64) -> Result<PreparedDataset> {
    match dataset {
        CompareDataset::None => Ok(PreparedDataset {
            _temp_workspace: None,
            label: dataset.label(),
            conversations: None,
            messages: None,
            sqlite_path: None,
            portable_json_path: None,
            chatgpt_json_path: None,
        }),
        CompareDataset::Preset(preset) => {
            let cfg = SeedConfig::from_preset(*preset, seed);
            generate_prepared_dataset(cfg, preset.file_stem())
        }
        CompareDataset::Custom {
            total_messages,
            messages_per_conversation,
        } => {
            let cfg = SeedConfig::custom(seed, *total_messages, *messages_per_conversation);
            generate_prepared_dataset(cfg, &format!("seed_{total_messages}"))
        }
        CompareDataset::ExistingPath(path) => {
            if !path.exists() {
                bail!(
                    "comparison dataset path '{}' does not exist",
                    path.display()
                );
            }
            if path.is_file() {
                let (conversations, messages) = validate_seeded_sqlite_file(path)?;
                let parent = path.parent();
                let chatgpt_json_path =
                    parent.and_then(|dir| find_matching_file(dir, "chatgpt_", ".json"));
                let portable_json_path = parent
                    .and_then(|dir| find_file_with_ext_excluding_prefix(dir, ".json", "chatgpt_"));
                let label = format!(
                    "{} ({conversations} chats, {messages} msgs)",
                    path.display()
                );
                Ok(PreparedDataset {
                    _temp_workspace: None,
                    label,
                    conversations: Some(conversations),
                    messages: Some(messages),
                    sqlite_path: Some(path.clone()),
                    portable_json_path,
                    chatgpt_json_path,
                })
            } else if path.is_dir() {
                let sqlite_path = find_file_with_ext_excluding_prefix(path, ".sqlite", "")
                    .or_else(|| find_file_with_ext_excluding_prefix(path, ".db", ""));
                let Some(sqlite_path) = sqlite_path else {
                    bail!(
                        "dataset directory '{}' does not contain a .sqlite or .db file",
                        path.display()
                    );
                };
                let (conversations, messages) = validate_seeded_sqlite_file(&sqlite_path)?;
                let chatgpt_json_path = find_matching_file(path, "chatgpt_", ".json");
                let portable_json_path =
                    find_file_with_ext_excluding_prefix(path, ".json", "chatgpt_");
                let label = format!(
                    "{} ({conversations} chats, {messages} msgs)",
                    path.display()
                );
                Ok(PreparedDataset {
                    _temp_workspace: None,
                    label,
                    conversations: Some(conversations),
                    messages: Some(messages),
                    sqlite_path: Some(sqlite_path),
                    portable_json_path,
                    chatgpt_json_path,
                })
            } else {
                bail!(
                    "comparison dataset path '{}' is neither a file nor a directory",
                    path.display()
                );
            }
        }
    }
}

fn generate_prepared_dataset(cfg: SeedConfig, stem: &str) -> Result<PreparedDataset> {
    let temp = TempDir::new().context("failed to create temporary seeded dataset workspace")?;
    let sqlite_path = temp.path().join(format!("{stem}.sqlite"));
    let portable_json_path = temp.path().join(format!("{stem}.json"));
    let chatgpt_json_path = temp.path().join(format!("chatgpt_{stem}.json"));

    let (convs, msgs) = seed_sqlite_database(cfg, &sqlite_path)
        .with_context(|| format!("failed to seed comparison SQLite dataset ({stem})"))?;
    // Flush WAL frames into the primary database file so per-run copies are self-contained.
    if let Ok(conn) = open_configured_sqlite(&sqlite_path) {
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }
    let _ = export_portable_json(cfg, &portable_json_path)
        .with_context(|| format!("failed to export comparison portable JSON ({stem})"))?;
    let _ = export_chatgpt_json(cfg, &chatgpt_json_path)
        .with_context(|| format!("failed to export comparison ChatGPT JSON ({stem})"))?;

    Ok(PreparedDataset {
        _temp_workspace: Some(temp),
        label: format!("{stem} ({convs} chats, {msgs} msgs)"),
        conversations: Some(convs),
        messages: Some(msgs),
        sqlite_path: Some(sqlite_path),
        portable_json_path: Some(portable_json_path),
        chatgpt_json_path: Some(chatgpt_json_path),
    })
}

const SQLITE_HEADER_MAGIC: &[u8; 16] = b"SQLite format 3\0";

fn has_sqlite_header(path: &Path) -> Result<bool> {
    let mut file = fs::File::open(path)
        .with_context(|| format!("failed to open comparison dataset '{}'", path.display()))?;
    let mut header = [0u8; 16];
    let bytes_read = file.read(&mut header).with_context(|| {
        format!(
            "failed to read SQLite header from comparison dataset '{}'",
            path.display()
        )
    })?;
    Ok(bytes_read == SQLITE_HEADER_MAGIC.len() && &header == SQLITE_HEADER_MAGIC)
}

fn validate_seeded_sqlite_file(path: &Path) -> Result<(usize, usize)> {
    if !has_sqlite_header(path)? {
        bail!(
            "comparison dataset '{}' is not a valid SQLite 3 database (missing SQLite header); pass a seeded .sqlite/.db file or a seed output directory rather than a JSON export or arbitrary file",
            path.display()
        );
    }
    let (conversations, messages) = inspect_sqlite_counts(path);
    match (conversations, messages) {
        (Some(convs), Some(msgs)) => Ok((convs, msgs)),
        _ => bail!(
            "comparison dataset '{}' is not a valid seeded Shale SQLite database (missing required 'conversations' and/or 'messages' tables)",
            path.display()
        ),
    }
}

pub(super) fn inspect_sqlite_counts(path: &Path) -> (Option<usize>, Option<usize>) {
    if !has_sqlite_header(path).unwrap_or(false) {
        return (None, None);
    }
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return (None, None);
    };
    let convs = conn
        .query_row("SELECT COUNT(*) FROM conversations;", [], |r| {
            r.get::<_, i64>(0)
        })
        .ok()
        .and_then(|v| usize::try_from(v).ok());
    let msgs = conn
        .query_row("SELECT COUNT(*) FROM messages;", [], |r| r.get::<_, i64>(0))
        .ok()
        .and_then(|v| usize::try_from(v).ok());
    (convs, msgs)
}

fn find_matching_file(dir: &Path, prefix: &str, suffix: &str) -> Option<PathBuf> {
    let mut matches: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| name.starts_with(prefix) && name.ends_with(suffix))
        })
        .collect();
    matches.sort();
    matches.into_iter().next()
}

fn find_file_with_ext_excluding_prefix(
    dir: &Path,
    suffix: &str,
    excluded_prefix: &str,
) -> Option<PathBuf> {
    let mut matches: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| {
                        name.ends_with(suffix)
                            && (excluded_prefix.is_empty() || !name.starts_with(excluded_prefix))
                    })
        })
        .collect();
    matches.sort();
    matches.into_iter().next()
}

pub(super) fn append_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

pub(crate) fn copy_sqlite_with_sidecars(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    fs::copy(src, dst).with_context(|| {
        format!(
            "failed copying SQLite database {} to {}",
            src.display(),
            dst.display()
        )
    })?;
    for suffix in ["-wal", "-shm"] {
        let src_sidecar = append_path_suffix(src, suffix);
        let dst_sidecar = append_path_suffix(dst, suffix);
        if src_sidecar.is_file() {
            fs::copy(&src_sidecar, &dst_sidecar).with_context(|| {
                format!(
                    "failed copying SQLite sidecar {} to {}",
                    src_sidecar.display(),
                    dst_sidecar.display()
                )
            })?;
        } else {
            let _ = fs::remove_file(&dst_sidecar);
        }
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)
        .with_context(|| format!("failed creating destination directory {}", dst.display()))?;
    for entry in fs::read_dir(src)
        .with_context(|| format!("failed reading profile directory {}", src.display()))?
    {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if file_type.is_file() {
            fs::copy(&src_path, &dst_path).with_context(|| {
                format!(
                    "failed copying profile file {} to {}",
                    src_path.display(),
                    dst_path.display()
                )
            })?;
        }
    }
    Ok(())
}

fn find_app_profile_override<'a>(
    app_profiles: &'a HashMap<String, PathBuf>,
    app_name: &str,
) -> Option<&'a PathBuf> {
    app_profiles
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(app_name))
        .map(|(_, v)| v)
}

pub(super) fn ensure_profile_dirs(launch: &IsolatedLaunchSpec) {
    let _ = fs::create_dir_all(&launch.home_dir);
    let _ = fs::create_dir_all(launch.home_dir.join("Library").join("Application Support"));
    let _ = fs::create_dir_all(launch.home_dir.join("Library").join("Caches"));
    let _ = fs::create_dir_all(&launch.cfg_dir);
    let _ = fs::create_dir_all(&launch.data_dir);
    let _ = fs::create_dir_all(&launch.cache_dir);
    let _ = fs::create_dir_all(&launch.user_data_dir);
    let _ = fs::create_dir_all(&launch.seed_export_dir);
}

pub(super) fn stage_profile_dataset(
    app: &ResolvedAppInfo,
    launch: &IsolatedLaunchSpec,
    prepared: &PreparedDataset,
    app_profiles: &HashMap<String, PathBuf>,
) -> Result<StagedProfileFiles> {
    ensure_profile_dirs(launch);

    let lower_name = app.name.to_ascii_lowercase();
    let mut staged_sqlite = None;
    let mut staged_portable = None;
    let mut staged_chatgpt = None;

    if let Some(src_sqlite) = &prepared.sqlite_path {
        if lower_name == "shale" {
            copy_sqlite_with_sidecars(src_sqlite, &launch.shale_db_path)?;
            staged_sqlite = Some(launch.shale_db_path.clone());
        } else {
            let export_sqlite = launch.seed_export_dir.join("dataset.sqlite");
            copy_sqlite_with_sidecars(src_sqlite, &export_sqlite)?;
            staged_sqlite = Some(export_sqlite);
        }
    }
    if let Some(src_portable) = &prepared.portable_json_path {
        let dst = launch.seed_export_dir.join("shale_corpus.json");
        fs::copy(src_portable, &dst).with_context(|| {
            format!(
                "failed staging portable dataset JSON {} to {}",
                src_portable.display(),
                dst.display()
            )
        })?;
        staged_portable = Some(dst);
    }
    if let Some(src_chatgpt) = &prepared.chatgpt_json_path {
        let dst = launch.seed_export_dir.join("chatgpt_conversations.json");
        fs::copy(src_chatgpt, &dst).with_context(|| {
            format!(
                "failed staging ChatGPT dataset JSON {} to {}",
                src_chatgpt.display(),
                dst.display()
            )
        })?;
        staged_chatgpt = Some(dst);
    }

    if let Some(profile_src) = find_app_profile_override(app_profiles, &app.name) {
        if !profile_src.is_dir() {
            bail!(
                "pre-imported profile for '{}' at '{}' is not an existing directory",
                app.name,
                profile_src.display()
            );
        }
        let target_dir = if is_electron_target(&lower_name) {
            &launch.user_data_dir
        } else {
            &launch.data_dir
        };
        copy_dir_recursive(profile_src, target_dir)?;
        return Ok(StagedProfileFiles {
            status: ProfileDatasetStatus::SeededProfileDir(profile_src.clone()),
            sqlite_path: staged_sqlite,
            portable_json_path: staged_portable,
            chatgpt_json_path: staged_chatgpt,
        });
    }

    let status = if prepared.sqlite_path.is_none()
        && prepared.portable_json_path.is_none()
        && prepared.chatgpt_json_path.is_none()
    {
        ProfileDatasetStatus::EmptyProfile
    } else if lower_name == "shale" && staged_sqlite.is_some() {
        ProfileDatasetStatus::SeededSqlite
    } else {
        ProfileDatasetStatus::ExportStagedUnimported
    };

    Ok(StagedProfileFiles {
        status,
        sqlite_path: staged_sqlite,
        portable_json_path: staged_portable,
        chatgpt_json_path: staged_chatgpt,
    })
}
