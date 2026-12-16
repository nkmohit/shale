//! Regression coverage for release tag gates (issue 138).
//!
//! A `v*` push must fail when Apple or Windows signing secrets are missing,
//! must reject a tag that does not match the cargo metadata workspace version,
//! and must not publish until tests and the performance gate succeed.
//! `workflow_dispatch` keeps the unsigned dry-run path and never publishes.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

const RELEASE_WORKFLOW: &str = include_str!("../../../.github/workflows/release.yml");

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

#[test]
fn tag_push_without_apple_secrets_fails_closed() {
    let output = run(&["macos-plan"], &[("GITHUB_EVENT_NAME", "push")]);
    assert_failed(&output);
    assert_eq!(stdout(&output), "");
    let err = stderr(&output);
    for name in [
        "APPLE_CERTIFICATE_P12",
        "APPLE_CERTIFICATE_PASSWORD",
        "APPLE_SIGNING_IDENTITY",
        "APPLE_ID",
        "APPLE_APP_SPECIFIC_PASSWORD",
        "APPLE_TEAM_ID",
    ] {
        assert!(err.contains(name), "missing {name} in:\n{err}");
    }
}

#[test]
fn missing_event_name_fails_closed_for_apple_and_windows() {
    assert_failed(&run(&["macos-plan"], &[]));
    assert_failed(&run(&["windows-plan"], &[]));
}

#[test]
fn tag_push_with_signing_but_without_notary_fails() {
    let env = signing_env(APPLE_SIGNING, "push");
    let output = run(&["macos-plan"], &env);
    assert_failed(&output);
    let err = stderr(&output);
    assert!(err.contains("APPLE_ID"), "{err}");
    assert!(err.contains("APPLE_APP_SPECIFIC_PASSWORD"), "{err}");
    assert!(err.contains("APPLE_TEAM_ID"), "{err}");
    assert!(!err.contains("Missing signing secrets"), "{err}");
    assert_secrets_redacted(&output, &apple_sentinels());
}

#[test]
fn tag_push_with_all_apple_secrets_signs_and_notarizes() {
    let env = apple_env("push", true);
    let output = run(&["macos-plan"], &env);
    assert_ok(&output);
    assert_eq!(stdout(&output), "signing=yes\nnotary=yes\n");
    assert_eq!(stderr(&output), "");
    assert_secrets_redacted(&output, &apple_sentinels());
}

#[test]
fn whitespace_only_notary_secret_fails_a_tag_push() {
    let mut env = apple_env("push", true);
    for pair in &mut env {
        if pair.0 == "APPLE_TEAM_ID" {
            pair.1 = " \t ";
        }
    }
    let output = run(&["macos-plan"], &env);
    assert_failed(&output);
    let err = stderr(&output);
    assert!(err.contains("APPLE_TEAM_ID"), "{err}");
    assert_secrets_redacted(&output, &apple_sentinels());
}

#[test]
fn workflow_dispatch_without_apple_secrets_stays_unsigned() {
    let output = run(
        &["macos-plan"],
        &[("GITHUB_EVENT_NAME", "workflow_dispatch")],
    );
    assert_ok(&output);
    assert_eq!(stdout(&output), "signing=no\nnotary=no\n");
}

#[test]
fn workflow_dispatch_with_signing_only_skips_notarization() {
    let env = signing_env(APPLE_SIGNING, "workflow_dispatch");
    let output = run(&["macos-plan"], &env);
    assert_ok(&output);
    assert_eq!(stdout(&output), "signing=yes\nnotary=no\n");
    assert_secrets_redacted(&output, &apple_sentinels());
}

#[test]
fn workflow_dispatch_with_notary_only_cannot_notarize() {
    let env = signing_env(APPLE_NOTARY, "workflow_dispatch");
    let output = run(&["macos-plan"], &env);
    assert_ok(&output);
    assert_eq!(stdout(&output), "signing=no\nnotary=no\n");
    assert_secrets_redacted(&output, &apple_sentinels());
}

#[test]
fn workflow_dispatch_with_all_apple_secrets_signs_and_notarizes() {
    let env = apple_env("workflow_dispatch", true);
    let output = run(&["macos-plan"], &env);
    assert_ok(&output);
    assert_eq!(stdout(&output), "signing=yes\nnotary=yes\n");
    assert_secrets_redacted(&output, &apple_sentinels());
}

#[test]
fn tag_push_without_windows_secrets_fails_closed() {
    let output = run(&["windows-plan"], &[("GITHUB_EVENT_NAME", "push")]);
    assert_failed(&output);
    assert_eq!(stdout(&output), "");
    let err = stderr(&output);
    assert!(err.contains("WINDOWS_CERTIFICATE_PFX"), "{err}");
    assert!(err.contains("WINDOWS_CERTIFICATE_PASSWORD"), "{err}");
}

#[test]
fn tag_push_with_windows_secrets_signs() {
    let env = signing_env(WINDOWS_SIGNING, "push");
    let output = run(&["windows-plan"], &env);
    assert_ok(&output);
    assert_eq!(stdout(&output), "signing=yes\n");
    assert_eq!(stderr(&output), "");
    assert_secrets_redacted(
        &output,
        &WINDOWS_SIGNING
            .iter()
            .map(|(_, value)| *value)
            .collect::<Vec<_>>(),
    );
}

#[test]
fn workflow_dispatch_without_windows_secrets_skips_signing() {
    let output = run(
        &["windows-plan"],
        &[("GITHUB_EVENT_NAME", "workflow_dispatch")],
    );
    assert_ok(&output);
    assert_eq!(stdout(&output), "signing=no\n");
}

#[test]
fn compare_versions_strips_one_leading_v() {
    let matched = run(&["compare-versions", "v0.1.0", "0.1.0"], &[]);
    assert_ok(&matched);
    assert!(stdout(&matched).contains("matches cargo metadata workspace version 0.1.0"));

    let bare = run(&["compare-versions", "0.1.0", "0.1.0"], &[]);
    assert_ok(&bare);

    let ahead = run(&["compare-versions", "v0.2.0", "0.1.0"], &[]);
    assert_failed(&ahead);
    let err = stderr(&ahead);
    assert!(err.contains("v0.2.0"), "{err}");
    assert!(err.contains("0.1.0"), "{err}");
    assert!(err.contains("does not match"), "{err}");

    let doubled = run(&["compare-versions", "vv0.1.0", "0.1.0"], &[]);
    assert_failed(&doubled);
}

#[test]
fn cargo_metadata_workspace_version_matches_manifest() {
    assert_eq!(workspace_version(), manifest_workspace_version());
}

#[test]
fn assert_tag_version_rejects_a_tag_that_skips_the_workspace_bump() {
    let workspace = workspace_version();
    let output = run(&["assert-tag-version"], &[("GITHUB_REF_NAME", "v9.9.9")]);
    assert_failed(&output);
    let err = stderr(&output);
    assert!(err.contains("v9.9.9"), "{err}");
    assert!(err.contains(workspace.as_str()), "{err}");
    assert!(err.contains("does not match"), "{err}");
    assert!(!err.contains("path+file"), "{err}");
}

#[test]
fn assert_tag_version_accepts_the_workspace_version() {
    let version = workspace_version();
    let ref_name = format!("v{version}");
    let output = run(
        &["assert-tag-version"],
        &[("GITHUB_REF_NAME", ref_name.as_str())],
    );
    assert_ok(&output);
    assert!(
        stdout(&output).contains(ref_name.as_str()),
        "{}",
        stdout(&output)
    );
    assert!(
        stdout(&output).contains(version.as_str()),
        "{}",
        stdout(&output)
    );
}

#[test]
fn assert_tag_version_requires_a_ref_name() {
    let output = run(&["assert-tag-version"], &[]);
    assert_failed(&output);
    assert!(
        stderr(&output).contains("GITHUB_REF_NAME"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn publish_waits_for_version_tests_perf_gate_and_builds() {
    let publish = job_block(RELEASE_WORKFLOW, "publish");
    assert_eq!(
        needs(&publish),
        vec![
            "verify-tag-version",
            "test",
            "perf-gate",
            "build-macos",
            "build-linux",
            "build-windows",
        ]
    );
    assert!(
        publish.contains("github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')"),
        "workflow_dispatch must not publish a GitHub Release"
    );
}

#[test]
fn release_jobs_enforce_version_tests_and_perf_gate() {
    let version = job_block(RELEASE_WORKFLOW, "verify-tag-version");
    assert!(version.contains("release_guards.sh assert-tag-version"));
    assert!(version.contains("startsWith(github.ref, 'refs/tags/v')"));
    assert!(
        version.lines().all(|line| !line.starts_with("    if:")),
        "verify-tag-version must succeed on workflow_dispatch so build jobs are not skipped"
    );

    let test_job = job_block(RELEASE_WORKFLOW, "test");
    assert!(test_job.contains("cargo test --workspace --exclude shale-ui --locked"));
    assert!(test_job.contains("cargo test -p shale-ui --lib --test ui_interactions --locked"));

    let perf = job_block(RELEASE_WORKFLOW, "perf-gate");
    assert!(perf.contains("shale-bench"));
    assert!(perf.contains("ci --fail-on-budget"));
    assert!(perf.contains("30000000"));

    for job in [
        "test",
        "perf-gate",
        "build-macos",
        "build-linux",
        "build-windows",
    ] {
        let deps = needs(&job_block(RELEASE_WORKFLOW, job));
        assert!(
            deps.iter().any(|dep| dep == "verify-tag-version"),
            "{job} must wait for the tag version check, needs={deps:?}"
        );
    }
}

#[test]
fn signing_steps_call_the_guard_before_the_unsigned_path() {
    let macos = job_block(RELEASE_WORKFLOW, "build-macos");
    let plan = macos
        .find("release_guards.sh macos-plan")
        .expect("macOS signing step missing macos-plan");
    let build = macos
        .find("name: Build release binary")
        .expect("macOS release build step missing");
    let ad_hoc = macos
        .find("codesign --force --deep --sign -")
        .expect("workflow_dispatch ad-hoc signature path was removed");
    assert!(
        plan < build,
        "macOS signing guard must run before the release build"
    );
    assert!(
        plan < ad_hoc,
        "signing guard must run before ad-hoc codesign"
    );

    let windows = job_block(RELEASE_WORKFLOW, "build-windows");
    assert_eq!(windows.matches("release_guards.sh windows-plan").count(), 3);
    assert!(!windows.contains("IsNullOrEmpty($env:WINDOWS_CERTIFICATE_PFX)"));
    assert!(!windows.contains("IsNullOrEmpty($env:WINDOWS_CERTIFICATE_PASSWORD)"));
    let plan_at = windows
        .find("windows-plan")
        .expect("Windows signing steps missing windows-plan");
    let build_at = windows
        .find("name: Build release binary")
        .expect("Windows release build step missing");
    let skip_at = windows
        .find("exit 0")
        .expect("workflow_dispatch Windows skip path was removed");
    assert!(
        plan_at < build_at,
        "Windows signing guard must run before the release build"
    );
    assert!(
        plan_at < skip_at,
        "Windows signing guard must run before the unsigned skip"
    );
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

#[test]
fn shale_wxs_allows_same_version_upgrades_and_matches_winget_upgrade_code() {
    let wxs = read_repo_normalized("packaging/windows/shale.wxs");
    let major_upgrade_start = wxs
        .find("<MajorUpgrade")
        .expect("shale.wxs missing <MajorUpgrade");
    let major_upgrade_end = wxs[major_upgrade_start..]
        .find("/>")
        .expect("shale.wxs <MajorUpgrade not closed");
    let major_upgrade = &wxs[major_upgrade_start..major_upgrade_start + major_upgrade_end];
    assert!(
        major_upgrade.contains(r#"AllowSameVersionUpgrades="yes""#),
        "shale.wxs <MajorUpgrade> must set AllowSameVersionUpgrades=\"yes\":\n{major_upgrade}"
    );
    assert!(
        major_upgrade.contains("DowngradeErrorMessage="),
        "shale.wxs <MajorUpgrade> must keep DowngradeErrorMessage:\n{major_upgrade}"
    );

    let upgrade_code_marker = r#"UpgradeCode=""#;
    let code_start = wxs
        .find(upgrade_code_marker)
        .expect("shale.wxs missing UpgradeCode")
        + upgrade_code_marker.len();
    let code_end = wxs[code_start..]
        .find('"')
        .expect("shale.wxs UpgradeCode missing closing quote");
    let upgrade_code = &wxs[code_start..code_start + code_end];

    let installer_yaml =
        read_repo_normalized("packaging/windows/winget/Shale.Shale.installer.yaml");
    assert_eq!(
        extract_yaml_scalar(&installer_yaml, "UpgradeCode"),
        format!("{{{upgrade_code}}}"),
        "WinGet installer manifest UpgradeCode must match shale.wxs"
    );
    assert_eq!(extract_yaml_scalar(&installer_yaml, "DisplayName"), "Shale");
    assert_eq!(
        extract_yaml_scalar(&installer_yaml, "Publisher"),
        "Shale Contributors"
    );
}

#[test]
fn windows_release_workflow_maps_msi_version_via_release_guard() {
    let windows = job_block(RELEASE_WORKFLOW, "build-windows");
    assert!(
        windows.contains("release_guards.sh msi-version"),
        "build-windows must derive MSI_VERSION via release_guards.sh msi-version"
    );
    assert!(
        !windows.contains(r#"MSI_VERSION="${VERSION%%-*}""#),
        "build-windows must not drop prerelease suffix when computing MSI_VERSION"
    );
}

#[test]
fn msi_version_mapping_preserves_distinct_ordered_prerelease_and_final_versions() {
    let ordered_semvers = [
        "0.2.0-dev",
        "0.2.0-dev.1",
        "0.2.0-nightly.1",
        "0.2.0-alpha.1",
        "0.2.0-alpha.2",
        "0.2.0-beta.1",
        "0.2.0-rc.1",
        "0.2.0-rc.2",
        "0.2.0",
        "0.2.1-dev",
        "0.2.1-rc.1",
        "0.2.1",
    ];

    let mapped: Vec<(String, (u16, u16, u16, u16))> = ordered_semvers
        .iter()
        .map(|semver| {
            let msi = msi_version_via_guard(semver);
            let quad = parse_msi_quad(&msi);
            (msi, quad)
        })
        .collect();

    for pair in mapped.windows(2) {
        assert!(
            pair[0].1 < pair[1].1,
            "expected strict MSI ordering: {} ({:?}) < {} ({:?})",
            pair[0].0,
            pair[0].1,
            pair[1].0,
            pair[1].1
        );
    }

    let rc1 = msi_version_via_guard("0.2.0-rc.1");
    let final_v = msi_version_via_guard("0.2.0");
    assert_ne!(rc1, final_v, "RC and final MSI versions must never collide");
    assert_eq!(parse_msi_quad(&final_v), (0, 2, 0, 65535));

    let custom = msi_version_via_guard("0.2.0-preview.7");
    let custom_quad = parse_msi_quad(&custom);
    assert_eq!((custom_quad.0, custom_quad.1, custom_quad.2), (0, 2, 0));
    assert!(
        custom_quad.3 < 65535,
        "custom prerelease revision must be strictly less than final: {custom}"
    );
    assert_eq!(
        custom,
        msi_version_via_guard("0.2.0-preview.7"),
        "custom prerelease mapping must be deterministic"
    );

    for invalid in [
        "0.2",
        "256.0.0",
        "0.256.0",
        "0.0.65536",
        "0.2.0-",
        "0.2.0-rc..1",
        "not-a-version",
    ] {
        let output = run(&["msi-version", invalid], &[]);
        assert_failed(&output);
    }
}

#[test]
fn winget_templates_are_multifile_and_synced_with_workspace_version() {
    assert!(
        !repo_root().join("packaging/windows/winget.yaml").exists(),
        "legacy singleton packaging/windows/winget.yaml must be removed"
    );

    let ws_version = manifest_workspace_version();
    let expected_msi_version = msi_version_via_guard(&ws_version);

    let version_yaml = read_repo_normalized("packaging/windows/winget/Shale.Shale.yaml");
    let locale_yaml =
        read_repo_normalized("packaging/windows/winget/Shale.Shale.locale.en-US.yaml");
    let installer_yaml =
        read_repo_normalized("packaging/windows/winget/Shale.Shale.installer.yaml");

    for (label, content, expected_type, expected_schema) in [
        (
            "Shale.Shale.yaml",
            &version_yaml,
            "version",
            "https://aka.ms/winget-manifest.version.1.6.0.schema.json",
        ),
        (
            "Shale.Shale.locale.en-US.yaml",
            &locale_yaml,
            "defaultLocale",
            "https://aka.ms/winget-manifest.defaultLocale.1.6.0.schema.json",
        ),
        (
            "Shale.Shale.installer.yaml",
            &installer_yaml,
            "installer",
            "https://aka.ms/winget-manifest.installer.1.6.0.schema.json",
        ),
    ] {
        assert!(
            !content.contains("ManifestType: singleton"),
            "{label} must not be a singleton manifest"
        );
        assert!(
            content.contains(expected_schema),
            "{label} missing expected schema {expected_schema}"
        );
        assert_eq!(
            extract_yaml_scalar(content, "PackageIdentifier"),
            "Shale.Shale",
            "{label} PackageIdentifier mismatch"
        );
        assert_eq!(
            extract_yaml_scalar(content, "PackageVersion"),
            ws_version,
            "{label} PackageVersion must match workspace Cargo.toml version"
        );
        assert_eq!(
            extract_yaml_scalar(content, "ManifestType"),
            expected_type,
            "{label} ManifestType mismatch"
        );
        assert_eq!(
            extract_yaml_scalar(content, "ManifestVersion"),
            "1.6.0",
            "{label} ManifestVersion mismatch"
        );
    }

    assert_eq!(extract_yaml_scalar(&version_yaml, "DefaultLocale"), "en-US");
    assert_eq!(extract_yaml_scalar(&locale_yaml, "PackageLocale"), "en-US");
    assert_eq!(
        extract_yaml_scalar(&locale_yaml, "ReleaseNotesUrl"),
        format!("https://github.com/nkmohit/shale/releases/tag/v{ws_version}")
    );
    assert!(
        installer_yaml.contains(&format!(
            "https://github.com/nkmohit/shale/releases/download/v{ws_version}/shale-{ws_version}-x86_64-pc-windows-msvc.zip"
        )),
        "installer template zip URL out of sync with workspace version"
    );
    assert!(
        installer_yaml.contains(&format!(
            "https://github.com/nkmohit/shale/releases/download/v{ws_version}/shale-{ws_version}-x86_64.msi"
        )),
        "installer template MSI URL out of sync with workspace version"
    );
    assert_eq!(
        extract_yaml_scalar(&installer_yaml, "DisplayVersion"),
        expected_msi_version,
        "installer template DisplayVersion must match mapped MSI version for workspace version"
    );
}

#[test]
fn render_manifests_generates_multifile_winget_synced_for_prerelease_and_final() {
    let python = resolve_python_program();
    let arm_sha = "1111111111111111111111111111111111111111111111111111111111111111";
    let intel_sha = "2222222222222222222222222222222222222222222222222222222222222222";
    let zip_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let msi_sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    let mut rendered_display_versions = Vec::new();
    for version in ["0.2.0-rc.1", "0.2.0"] {
        let dir = tempfile::tempdir().expect("create tempdir");
        let checksums_path = dir.path().join("SHA256SUMS.txt");
        let output_dir = dir.path().join("out");
        let sums = format!(
            "{arm_sha}  shale-{version}-aarch64-apple-darwin.dmg\n\
             {intel_sha}  shale-{version}-x86_64-apple-darwin.dmg\n\
             {zip_sha}  shale-{version}-x86_64-pc-windows-msvc.zip\n\
             {msi_sha}  shale-{version}-x86_64.msi\n"
        );
        fs::write(&checksums_path, sums).expect("write SHA256SUMS.txt");

        let output = Command::new(&python)
            .current_dir(repo_root())
            .arg("packaging/scripts/render_manifests.py")
            .args(["--version", version])
            .arg("--checksums")
            .arg(&checksums_path)
            .arg("--output-dir")
            .arg(&output_dir)
            .output()
            .expect("execute render_manifests.py");
        assert_ok(&output);

        assert!(
            !output_dir.join("winget.yaml").exists(),
            "render_manifests.py must not emit legacy singleton winget.yaml"
        );

        let homebrew = fs::read_to_string(output_dir.join("shale.rb"))
            .expect("read rendered shale.rb")
            .replace("\r\n", "\n");
        assert!(homebrew.contains(&format!(r#"version "{version}""#)));
        assert!(homebrew.contains(arm_sha));
        assert!(homebrew.contains(intel_sha));
        assert!(!homebrew.contains("REPLACE_WITH_"));

        let version_yaml = fs::read_to_string(output_dir.join("Shale.Shale.yaml"))
            .expect("read rendered Shale.Shale.yaml")
            .replace("\r\n", "\n");
        let locale_yaml = fs::read_to_string(output_dir.join("Shale.Shale.locale.en-US.yaml"))
            .expect("read rendered Shale.Shale.locale.en-US.yaml")
            .replace("\r\n", "\n");
        let installer_yaml = fs::read_to_string(output_dir.join("Shale.Shale.installer.yaml"))
            .expect("read rendered Shale.Shale.installer.yaml")
            .replace("\r\n", "\n");

        for content in [&version_yaml, &locale_yaml, &installer_yaml] {
            assert_eq!(extract_yaml_scalar(content, "PackageVersion"), version);
            assert!(!content.contains("REPLACE_WITH_"));
            assert!(!content.contains("ManifestType: singleton"));
        }

        assert_eq!(
            extract_yaml_scalar(&version_yaml, "ManifestType"),
            "version"
        );
        assert_eq!(
            extract_yaml_scalar(&locale_yaml, "ManifestType"),
            "defaultLocale"
        );
        assert_eq!(
            extract_yaml_scalar(&locale_yaml, "ReleaseNotesUrl"),
            format!("https://github.com/nkmohit/shale/releases/tag/v{version}")
        );
        assert_eq!(
            extract_yaml_scalar(&installer_yaml, "ManifestType"),
            "installer"
        );
        assert!(installer_yaml.contains(&format!(
            "https://github.com/nkmohit/shale/releases/download/v{version}/shale-{version}-x86_64-pc-windows-msvc.zip"
        )));
        assert!(installer_yaml.contains(&format!(
            "https://github.com/nkmohit/shale/releases/download/v{version}/shale-{version}-x86_64.msi"
        )));
        assert!(installer_yaml.contains(&zip_sha.to_ascii_uppercase()));
        assert!(installer_yaml.contains(&msi_sha.to_ascii_uppercase()));

        let expected_msi_version = msi_version_via_guard(version);
        let display_version = extract_yaml_scalar(&installer_yaml, "DisplayVersion");
        assert_eq!(
            display_version, expected_msi_version,
            "WinGet AppsAndFeaturesEntries.DisplayVersion must match MSI ProductVersion for {version}"
        );
        rendered_display_versions.push(display_version);
    }

    assert_ne!(
        rendered_display_versions[0], rendered_display_versions[1],
        "RC and final WinGet installer manifests must have distinct MSI DisplayVersions"
    );
}

#[test]
fn linux_release_builds_on_older_glibc_with_appstream_and_zsync() {
    let linux = job_block(RELEASE_WORKFLOW, "build-linux");

    // Must target Ubuntu 22.04 (glibc 2.35) rather than ubuntu-latest (24.04 / glibc 2.39).
    assert!(
        linux
            .lines()
            .any(|line| line.trim() == "runs-on: ubuntu-22.04"),
        "build-linux must run on ubuntu-22.04 for older glibc compatibility:\n{linux}"
    );
    assert!(
        !linux
            .lines()
            .any(|line| line.trim() == "runs-on: ubuntu-latest"),
        "build-linux must not run on ubuntu-latest:\n{linux}"
    );

    // Must install appstream, desktop-file-utils, and zsync so AppStream validation
    // and .zsync generation run in release builds.
    for pkg in ["appstream", "desktop-file-utils", "zsync"] {
        assert!(
            linux.lines().any(|line| {
                let token = line.trim().trim_end_matches('\\').trim();
                token == pkg
            }),
            "build-linux must install `{pkg}`:\n{linux}"
        );
    }

    // Must ship the reverse-DNS desktop entry and target-triple AppImage + .zsync.
    assert!(
        linux.contains("packaging/linux/dev.shale.app.desktop"),
        "build-linux must package dev.shale.app.desktop:\n{linux}"
    );
    assert!(
        !linux.contains("shale.desktop"),
        "build-linux must not reference legacy shale.desktop:\n{linux}"
    );
    assert!(
        linux.contains("shale-${VERSION}-x86_64-unknown-linux-gnu.AppImage"),
        "build-linux must include the target triple in the AppImage filename:\n{linux}"
    );
    assert!(
        linux.contains(".zsync"),
        "build-linux must verify the generated .zsync file:\n{linux}"
    );
}

#[test]
fn appimage_script_embeds_update_info_and_enforces_appstream_validation() {
    let script = read_repo_normalized("packaging/linux/build-appimage.sh");

    assert!(
        !script.contains("--no-appstream"),
        "build-appimage.sh must not bypass AppStream validation with --no-appstream"
    );
    assert!(
        script.contains(
            "gh-releases-zsync|nkmohit|shale|latest|shale-*-${TARGET_TRIPLE}.AppImage.zsync"
        ),
        "build-appimage.sh must default to GitHub Releases zsync update information"
    );
    assert!(
        script.contains("-u \"${UPDATE_INFO}\""),
        "build-appimage.sh must pass -u update information to appimagetool"
    );
    assert!(
        script.contains("ZSYNC_PATH=\"${OUTPUT_ABS}.zsync\""),
        "build-appimage.sh must verify the generated .zsync file"
    );
    assert!(
        script.contains("appstreamcli validate --no-net"),
        "build-appimage.sh must run appstreamcli validate --no-net"
    );
    assert!(
        script.contains("appstreamcli validate-tree --no-net"),
        "build-appimage.sh must run appstreamcli validate-tree --no-net"
    );
    assert!(
        script.contains("dev.shale.app.desktop"),
        "build-appimage.sh must install dev.shale.app.desktop"
    );
    assert!(
        !script.contains("shale.desktop"),
        "build-appimage.sh must not reference legacy shale.desktop"
    );
}

#[test]
fn linux_desktop_and_appstream_metadata_ids_match_and_ci_validates_them() {
    let desktop_path = repo_root().join("packaging/linux/dev.shale.app.desktop");
    let legacy_desktop_path = repo_root().join("packaging/linux/shale.desktop");
    assert!(
        desktop_path.is_file(),
        "expected reverse-DNS desktop file at {}",
        desktop_path.display()
    );
    assert!(
        !legacy_desktop_path.exists(),
        "legacy desktop file {} should be removed in favor of dev.shale.app.desktop",
        legacy_desktop_path.display()
    );

    let metainfo = read_repo_normalized("packaging/linux/dev.shale.app.metainfo.xml");
    assert!(
        metainfo.contains("<id>dev.shale.app</id>"),
        "metainfo must declare <id>dev.shale.app</id>"
    );
    assert!(
        metainfo.contains("<launchable type=\"desktop-id\">dev.shale.app.desktop</launchable>"),
        "metainfo launchable desktop-id must match dev.shale.app.desktop"
    );
    assert!(
        !metainfo.contains(">shale.desktop<"),
        "metainfo must not launch legacy shale.desktop"
    );

    let ci = read_repo_normalized(".github/workflows/ci.yml");
    assert!(
        ci.contains("appstreamcli validate --no-net"),
        "CI must run appstreamcli validate --no-net on AppStream metadata"
    );
    assert!(
        ci.contains("desktop-file-validate packaging/linux/dev.shale.app.desktop"),
        "CI must validate packaging/linux/dev.shale.app.desktop"
    );
}
