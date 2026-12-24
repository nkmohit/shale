use super::*;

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
            "render-screenshots",
            "build-macos",
            "build-linux",
            "build-windows",
            "sbom",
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
    assert!(perf.contains("30000000"));

    for job in [
        "test",
        "perf-gate",
        "render-screenshots",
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

/// Regression for issue #417. ci.yml does not run on tags, so release.yml has to
/// enforce the same tests, runtime budgets and render check before publishing.
#[test]
fn release_gates_are_as_strict_as_ci() {
    let ci_workflow = read_repo_normalized(".github/workflows/ci.yml");
    let release_workflow = read_repo_normalized(".github/workflows/release.yml");

    let test_job = job_block(&release_workflow, "test");
    assert!(
        test_job.contains("os: [ubuntu-latest, macos-latest, windows-latest]"),
        "a release must be tested on every platform it ships"
    );
    assert!(test_job.contains("runs-on: ${{ matrix.os }}"));
    assert!(
        test_job.contains("shell: bash"),
        "pwsh on Windows would hide a failure of the first test command"
    );

    // Compare every cargo command, not selected ones, so that a gate added to only
    // one of the two workflows is noticed as well as a changed one.
    for (release_job, ci_job) in [
        ("perf-gate", "perf-and-size-gates"),
        ("render-screenshots", "render-screenshots"),
    ] {
        let released = cargo_commands(&job_block(&release_workflow, release_job));
        let checked = cargo_commands(&job_block(&ci_workflow, ci_job));
        assert!(!checked.is_empty(), "no cargo command in ci.yml {ci_job}");
        assert_eq!(
            released, checked,
            "release.yml {release_job} drifted from ci.yml {ci_job}"
        );
    }

    let perf_commands = cargo_commands(&job_block(&release_workflow, "perf-gate"));
    let bench = perf_commands
        .iter()
        .find(|command| command.contains("shale-bench --locked -- ci "))
        .expect("perf-gate must run the shale-bench ci suite");
    assert!(
        perf_commands
            .iter()
            .any(|command| command.contains("shale-bench --locked -- soak ")),
        "perf-gate must run the soak smoke"
    );
    assert!(
        cargo_commands(&job_block(&release_workflow, "render-screenshots"))
            .iter()
            .any(|command| command.contains("--test render_screenshots")),
        "a release must run the headless render check"
    );
    for flag in [
        "--binary target/release/shale",
        "--require-binary",
        "--app-gates",
        "--require-app-gates",
        "--fail-on-budget",
    ] {
        assert!(bench.contains(flag), "perf-gate is missing {flag}: {bench}");
    }
}

/// A second command that shares a prefix with an existing one, such as another
/// `soak` mode, must not be hidden by the first match.
#[test]
fn cargo_commands_lists_every_command_in_a_job() {
    let block = r#"  perf-gate:
    steps:
      # cargo run in a comment is not a command
      - name: Run cargo soak
        run: cargo run -p shale-bench -- soak --cycles 50
      - run: cargo run -p shale-bench -- soak --engine
      - run: |
          set -euo pipefail
          xvfb-run -a cargo run -p shale-bench -- ci \
            --app-gates \
            --fail-on-budget"#;
    assert_eq!(
        cargo_commands(block),
        [
            "cargo run -p shale-bench -- soak --cycles 50",
            "cargo run -p shale-bench -- soak --engine",
            "xvfb-run -a cargo run -p shale-bench -- ci --app-gates --fail-on-budget",
        ]
    );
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

/// Dictation needs both halves: the purpose string, without which macOS kills the
/// app on first microphone access, and the hardened-runtime entitlement.
#[test]
fn macos_bundle_declares_microphone_and_folder_use() {
    let info = include_str!("../../../../packaging/macos/Info.plist");
    assert!(info.contains("<key>NSMicrophoneUsageDescription</key>"));
    // macOS shows these when Shale first opens a file in one of the protected folders.
    for folder in ["Desktop", "Documents", "Downloads"] {
        assert!(info.contains(&format!("<key>NS{folder}FolderUsageDescription</key>")));
    }

    let entitlements = include_str!("../../../../packaging/macos/Shale.entitlements");
    assert!(entitlements.contains("<key>com.apple.security.device.audio-input</key>"));
    let macos = job_block(RELEASE_WORKFLOW, "build-macos");
    let hardened = macos
        .split("codesign ")
        .find(|command| command.contains("--options runtime"))
        .expect("hardened-runtime signing step");
    assert!(hardened.contains("--entitlements packaging/macos/Shale.entitlements"));
}
