//! Regression coverage for release tag gates (issues 138 and 417).
//!
//! A `v*` push must fail when Apple or Windows signing secrets are missing,
//! must reject a tag that does not match the cargo metadata workspace version,
//! and must not publish until the tests, performance gate and render check succeed.
//! `workflow_dispatch` keeps the unsigned dry-run path and never publishes.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;

use std::path::PathBuf;

use std::process::{Command, Output};

mod checksums_and_provenance;
mod packaging_and_manifests;
mod panic_strategy;
mod signing_and_workflow;
mod tarball_and_appimage;
mod windows_executable;
#[path = "../../build_support/windows_resource.rs"]
mod windows_resource;

const RELEASE_WORKFLOW: &str = include_str!("../../../../.github/workflows/release.yml");

const SECRET_NAMES: &[&str] = &[
    "APPLE_CERTIFICATE_P12",
    "APPLE_CERTIFICATE_PASSWORD",
    "APPLE_SIGNING_IDENTITY",
    "APPLE_ID",
    "APPLE_APP_SPECIFIC_PASSWORD",
    "APPLE_TEAM_ID",
    "WINDOWS_CERTIFICATE_PFX",
    "WINDOWS_CERTIFICATE_PASSWORD",
    "WINDOWS_TIMESTAMP_URL",
    "MINISIGN_SECRET_KEY",
    "MINISIGN_PASSWORD",
    "MINISIGN_SECRETS_EXPOSED",
    "RELEASE_PUBLIC_KEY_FILE",
];

const APPLE_SIGNING: &[(&str, &str)] = &[
    ("APPLE_CERTIFICATE_P12", "SENTINEL_P12_VALUE"),
    ("APPLE_CERTIFICATE_PASSWORD", "SENTINEL_P12_PASSWORD"),
    ("APPLE_SIGNING_IDENTITY", "SENTINEL_SIGNING_IDENTITY"),
];

const APPLE_NOTARY: &[(&str, &str)] = &[
    ("APPLE_ID", "SENTINEL_APPLE_ID"),
    ("APPLE_APP_SPECIFIC_PASSWORD", "SENTINEL_APPLE_APP_PASSWORD"),
    ("APPLE_TEAM_ID", "SENTINEL_APPLE_TEAM_ID"),
];

const WINDOWS_SIGNING: &[(&str, &str)] = &[
    ("WINDOWS_CERTIFICATE_PFX", "SENTINEL_PFX_VALUE"),
    ("WINDOWS_CERTIFICATE_PASSWORD", "SENTINEL_PFX_PASSWORD"),
];

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn guard_script() -> PathBuf {
    repo_root().join("packaging/scripts/release_guards.sh")
}

fn resolve_bash_program() -> PathBuf {
    #[cfg(windows)]
    {
        for candidate in [
            r"C:\Program Files\Git\bin\bash.exe",
            r"C:\Program Files\Git\usr\bin\bash.exe",
            r"C:\Program Files (x86)\Git\bin\bash.exe",
            r"C:\Program Files (x86)\Git\usr\bin\bash.exe",
        ] {
            let path = PathBuf::from(candidate);
            if path.is_file() {
                return path;
            }
        }
        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let lower = dir.to_string_lossy().to_ascii_lowercase();
                if lower.contains(r"\windows\system32") || lower.contains(r"\windows\syswow64") {
                    continue;
                }
                let candidate = dir.join("bash.exe");
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
    }
    PathBuf::from("bash")
}

fn run(args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(resolve_bash_program());
    cmd.arg(guard_script());
    cmd.args(args);
    cmd.env_remove("GITHUB_EVENT_NAME");
    cmd.env_remove("GITHUB_REF");
    cmd.env_remove("GITHUB_REF_NAME");
    for name in SECRET_NAMES {
        cmd.env_remove(*name);
    }
    for (key, value) in env {
        cmd.env(*key, *value);
    }
    cmd.output().expect("failed to execute release_guards.sh")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_ok(output: &Output) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        stdout(output),
        stderr(output)
    );
}

fn assert_failed(output: &Output) {
    assert_ne!(
        output.status.code(),
        Some(0),
        "expected failure, stdout:\n{}\nstderr:\n{}",
        stdout(output),
        stderr(output)
    );
}

fn assert_secrets_redacted(output: &Output, sentinels: &[&str]) {
    let combined = format!("{}{}", stdout(output), stderr(output));
    for sentinel in sentinels {
        assert!(
            !combined.contains(sentinel),
            "release guard wrote a secret value into its output:\n{combined}"
        );
    }
}

fn signing_env(
    secrets: &'static [(&'static str, &'static str)],
    event: &'static str,
) -> Vec<(&'static str, &'static str)> {
    let mut env = Vec::with_capacity(secrets.len() + 1);
    env.extend(secrets.iter().copied());
    env.push(("GITHUB_EVENT_NAME", event));
    env
}

fn apple_env(event: &'static str, notary: bool) -> Vec<(&'static str, &'static str)> {
    let mut env = signing_env(APPLE_SIGNING, event);
    if notary {
        env.extend(APPLE_NOTARY.iter().copied());
    }
    env
}

fn apple_sentinels() -> Vec<&'static str> {
    APPLE_SIGNING
        .iter()
        .chain(APPLE_NOTARY.iter())
        .map(|(_, value)| *value)
        .collect()
}

fn jobs_section(workflow: &str) -> String {
    let normalized = workflow.replace("\r\n", "\n");
    let marker = "\njobs:\n";
    let start = normalized
        .find(marker)
        .expect("release workflow missing jobs");
    normalized[start + 1..].to_string()
}

fn is_job_header(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("  ") else {
        return false;
    };
    if rest.starts_with(' ') {
        return false;
    }
    let Some(name) = rest.strip_suffix(':') else {
        return false;
    };
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn job_block(workflow: &str, job: &str) -> String {
    let section = jobs_section(workflow);
    let header = format!("  {job}:");
    let mut found = false;
    let mut block = Vec::new();
    for line in section.lines() {
        if !found {
            if line == header {
                found = true;
                block.push(line);
            }
            continue;
        }
        if is_job_header(line) {
            break;
        }
        block.push(line);
    }
    assert!(found, "release workflow missing job {job}");
    block.join("\n")
}

/// Returns every cargo command in `block`, in order, with backslash continuation
/// lines joined and whitespace collapsed. Comments and step names are skipped.
fn cargo_commands(block: &str) -> Vec<String> {
    block
        .replace("\\\n", " ")
        .lines()
        .map(|line| {
            let line = line.trim();
            let line = line.strip_prefix("- ").unwrap_or(line);
            line.strip_prefix("run: ").unwrap_or(line)
        })
        .filter(|line| !line.starts_with('#') && !line.starts_with("name:"))
        .filter(|line| line.split_whitespace().any(|word| word == "cargo"))
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect()
}

fn needs(block: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut in_needs = false;
    for line in block.lines() {
        let trimmed = line.trim();
        if !in_needs {
            let Some(rest) = trimmed.strip_prefix("needs:") else {
                continue;
            };
            let rest = rest.trim();
            if rest.is_empty() {
                in_needs = true;
                continue;
            }
            return inline_needs(rest);
        }
        if let Some(item) = trimmed.strip_prefix("- ") {
            items.push(yaml_token(item));
        } else {
            break;
        }
    }
    items
}

fn inline_needs(rest: &str) -> Vec<String> {
    let inner = rest.trim().trim_start_matches('[').trim_end_matches(']');
    inner
        .split(',')
        .map(yaml_token)
        .filter(|item| !item.is_empty())
        .collect()
}

fn yaml_token(value: &str) -> String {
    value
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .to_string()
}

fn workspace_version() -> String {
    let output = run(&["print-workspace-version"], &[]);
    assert_ok(&output);
    let version = stdout(&output).trim().to_string();
    assert!(
        !version.is_empty(),
        "cargo metadata did not return a workspace version"
    );
    version
}

fn manifest_workspace_version() -> String {
    let manifest =
        fs::read_to_string(repo_root().join("Cargo.toml")).expect("read workspace Cargo.toml");
    let mut in_package = false;
    for line in manifest.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_package = trimmed == "[workspace.package]";
            continue;
        }
        if !in_package {
            continue;
        }
        let Some(value) = trimmed.strip_prefix("version") else {
            continue;
        };
        let value = value
            .trim()
            .trim_start_matches('=')
            .trim()
            .trim_matches('"');
        assert!(!value.is_empty(), "workspace package version is empty");
        return value.to_string();
    }
    panic!("workspace.package version not found");
}

fn read_repo_normalized(rel: &str) -> String {
    fs::read_to_string(repo_root().join(rel))
        .unwrap_or_else(|err| panic!("failed to read {rel}: {err}"))
        .replace("\r\n", "\n")
}

fn resolve_python_program() -> String {
    for candidate in ["python3", "python"] {
        if let Ok(output) = Command::new(candidate)
            .args(["-c", "import sys; sys.exit(0)"])
            .output()
            && output.status.success()
        {
            return candidate.to_string();
        }
    }
    panic!("python3/python not found in PATH");
}

fn msi_version_via_guard(semver: &str) -> String {
    let output = run(&["msi-version", semver], &[]);
    assert_ok(&output);
    stdout(&output).replace("\r\n", "\n").trim().to_string()
}

fn parse_msi_quad(version: &str) -> (u16, u16, u16, u16) {
    let parts: Vec<&str> = version.split('.').collect();
    assert_eq!(
        parts.len(),
        4,
        "expected 4-part MSI version, got {version:?}"
    );
    let major: u16 = parts[0].parse().expect("major u16");
    let minor: u16 = parts[1].parse().expect("minor u16");
    let patch: u16 = parts[2].parse().expect("patch u16");
    let rev: u16 = parts[3].parse().expect("revision u16");
    assert!(major <= 255, "MSI major exceeds 255: {version}");
    assert!(minor <= 255, "MSI minor exceeds 255: {version}");
    (major, minor, patch, rev)
}

fn extract_yaml_scalar(content: &str, key: &str) -> String {
    let prefix = format!("{key}:");
    for line in content.replace("\r\n", "\n").lines() {
        let trimmed = line.trim();
        let candidate = trimmed.strip_prefix("- ").unwrap_or(trimmed).trim();
        if let Some(rest) = candidate.strip_prefix(&prefix) {
            return rest.trim().trim_matches('\'').trim_matches('"').to_string();
        }
    }
    panic!("YAML key {key:?} not found in:\n{content}");
}
