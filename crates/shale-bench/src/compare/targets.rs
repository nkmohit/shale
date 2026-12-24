//! Finds the programs to compare and their versions.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::{AppTargetSpec, ResolvedAppInfo};

pub(super) fn resolve_app_binary(spec: &AppTargetSpec) -> Option<ResolvedAppInfo> {
    let candidates = candidate_paths_for(spec);
    let found = candidates.into_iter().find(|p| p.is_file())?;
    let canonical = fs::canonicalize(&found).unwrap_or(found);
    let binary_size_bytes = fs::metadata(&canonical).map_or(0, |m| m.len());
    let version = detect_binary_version(&canonical, &spec.name);

    Some(ResolvedAppInfo {
        name: spec.name.clone(),
        binary_path: canonical,
        binary_size_bytes,
        version,
        extra_args: spec.extra_args.clone(),
    })
}

fn candidate_paths_for(spec: &AppTargetSpec) -> Vec<PathBuf> {
    let target_dir = std::env::var("CARGO_TARGET_DIR").ok();
    let local_app_data = std::env::var("LOCALAPPDATA").ok();
    let program_files = std::env::var("ProgramFiles").ok();
    let mut paths = candidate_paths_for_platform(
        spec,
        target_dir.as_deref(),
        local_app_data.as_deref(),
        program_files.as_deref(),
        std::env::consts::EXE_SUFFIX,
    );

    if spec.binary_override.is_none()
        && let Some(in_path) = search_in_path(&spec.name)
    {
        paths.push(in_path);
    }

    paths
}

/// Builds deterministic binary discovery candidates for a given platform executable suffix and
/// environment roots (pure helper so Windows `.exe` discovery can be unit-tested on any host).
#[must_use]
pub fn candidate_paths_for_platform(
    spec: &AppTargetSpec,
    cargo_target_dir: Option<&str>,
    local_app_data: Option<&str>,
    program_files: Option<&str>,
    exe_suffix: &str,
) -> Vec<PathBuf> {
    if let Some(ref explicit) = spec.binary_override {
        return vec![explicit.clone()];
    }

    let mut paths = Vec::new();
    let lower = spec.name.to_ascii_lowercase();

    match lower.as_str() {
        "shale" => {
            let shale_bin = format!("shale{exe_suffix}");
            let shale_app_bin = format!("shale-app{exe_suffix}");
            if let Some(target_dir) = cargo_target_dir {
                let base = PathBuf::from(target_dir);
                paths.push(base.join("release").join(&shale_bin));
                paths.push(base.join("release").join(&shale_app_bin));
            }
            paths.push(PathBuf::from("target").join("release").join(&shale_bin));
            paths.push(PathBuf::from("target").join("release").join(&shale_app_bin));
            if let Some(local) = local_app_data {
                let base = PathBuf::from(local);
                paths.push(base.join("Programs").join("Shale").join(&shale_bin));
                paths.push(base.join("Shale").join(&shale_bin));
            }
            if let Some(pf) = program_files {
                paths.push(PathBuf::from(pf).join("Shale").join(&shale_bin));
            }
            paths.push(PathBuf::from(
                "/Applications/Shale.app/Contents/MacOS/shale",
            ));
            paths.push(PathBuf::from("/usr/local/bin/shale"));
            paths.push(PathBuf::from("/usr/bin/shale"));
        }
        "cherry-studio" | "cherrystudio" => {
            if let Some(local) = local_app_data {
                let base = PathBuf::from(local);
                paths.push(
                    base.join("Programs")
                        .join("Cherry Studio")
                        .join(format!("Cherry Studio{exe_suffix}")),
                );
                paths.push(
                    base.join("Programs")
                        .join("cherry-studio")
                        .join(format!("Cherry Studio{exe_suffix}")),
                );
            }
            paths.push(PathBuf::from(
                "/Applications/Cherry Studio.app/Contents/MacOS/Cherry Studio",
            ));
            paths.push(PathBuf::from("/opt/Cherry Studio/cherry-studio"));
            paths.push(PathBuf::from("/usr/bin/cherry-studio"));
            paths.push(PathBuf::from("/usr/local/bin/cherry-studio"));
        }
        "chatbox" => {
            if let Some(local) = local_app_data {
                let base = PathBuf::from(local);
                paths.push(
                    base.join("Programs")
                        .join("Chatbox")
                        .join(format!("Chatbox{exe_suffix}")),
                );
                paths.push(
                    base.join("Programs")
                        .join("xyz.chatboxapp.app")
                        .join(format!("Chatbox{exe_suffix}")),
                );
            }
            paths.push(PathBuf::from(
                "/Applications/Chatbox.app/Contents/MacOS/Chatbox",
            ));
            paths.push(PathBuf::from("/opt/Chatbox/chatbox"));
            paths.push(PathBuf::from("/usr/bin/chatbox"));
            paths.push(PathBuf::from("/usr/local/bin/chatbox"));
        }
        _ => {
            paths.push(PathBuf::from(&spec.name));
            if !exe_suffix.is_empty() && !spec.name.ends_with(exe_suffix) {
                paths.push(PathBuf::from(format!("{}{exe_suffix}", spec.name)));
            }
        }
    }

    paths
}

fn search_in_path(bin_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let exe_suffix = std::env::consts::EXE_SUFFIX;
    for dir in std::env::split_paths(&path_var) {
        let full = dir.join(bin_name);
        if full.is_file() {
            return Some(full);
        }
        if !exe_suffix.is_empty() && !bin_name.ends_with(exe_suffix) {
            let with_ext = dir.join(format!("{bin_name}{exe_suffix}"));
            if with_ext.is_file() {
                return Some(with_ext);
            }
        }
    }
    None
}

fn detect_binary_version(binary_path: &Path, app_name: &str) -> String {
    // Only run `--version` auto-probe on known Shale CLI binaries; arbitrary GUI binaries
    // (like Electron apps without `--version` exit handling) might open a full window.
    if app_name.eq_ignore_ascii_case("shale")
        && let Ok(out) = Command::new(binary_path)
            .arg("--version")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !text.is_empty() {
            return text;
        }
    }
    if app_name.eq_ignore_ascii_case("shale") {
        format!("shale {}", env!("CARGO_PKG_VERSION"))
    } else {
        "local-binary".to_owned()
    }
}

/// Applies `--bin name=path` and `--arg name=flag` CLI overrides onto parsed [`AppTargetSpec`] entries.
pub fn apply_target_overrides(
    specs: &mut Vec<AppTargetSpec>,
    bin_overrides: &HashMap<String, PathBuf>,
    arg_overrides: &HashMap<String, Vec<String>>,
) {
    for (name, path) in bin_overrides {
        if let Some(existing) = specs.iter_mut().find(|s| s.name.eq_ignore_ascii_case(name)) {
            existing.binary_override = Some(path.clone());
        } else {
            specs.push(AppTargetSpec {
                name: name.clone(),
                binary_override: Some(path.clone()),
                extra_args: Vec::new(),
            });
        }
    }

    for (name, args) in arg_overrides {
        if let Some(existing) = specs.iter_mut().find(|s| s.name.eq_ignore_ascii_case(name)) {
            existing.extra_args.extend(args.iter().cloned());
        }
    }
}
