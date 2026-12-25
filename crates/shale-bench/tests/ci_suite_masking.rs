//! Regression for CI suite masking (issue #88).
//!
//! `cargo test` without `--no-fail-fast` stops at the first failing test binary.
//! The test job's shell is `bash -e`, so a second command in the same step never
//! runs. Run 49109254811 stopped at `shale-bench`'s `bench_suite` binary and never
//! started `shale-core`, `shale-mcp`, `shale-providers`, `shale-store`, or `shale-ui`.
//! `render_screenshots` was not in the workflow at all.
//!
//! This test replays that failure against the pre-fix script and against
//! `.github/workflows/ci.yml`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;
use std::path::PathBuf;

const WORKSPACE_CMD: &str = "cargo test --workspace --exclude shale-ui --no-fail-fast --locked";
const UI_CMD: &str = "cargo test -p shale-ui --lib --test ui_interactions --no-fail-fast --locked";
const SCREENSHOT_CMD: &str =
    "xvfb-run -a cargo test -p shale-ui --test render_screenshots --locked";
/// Same commit and compiler as the other non-MSRV CI jobs. `@stable` fails `msrv_toolchain`.
const PINNED_TOOLCHAIN: &str = "dtolnay/rust-toolchain@e3de266d830a87de7ef0d2a8fd0427848d6e58f1";
const PINNED_TOOLCHAIN_VERSION: &str = "toolchain: \"1.100.1\"";
const UI_STEP_IF: &str = "${{ !cancelled() && steps.workspace-tests.outcome != 'skipped' }}";
/// Skip every ordinary job when a private repo's nightly schedule fires.
const PRIVATE_SCHEDULE_SKIP: &str =
    "${{ github.event_name != 'schedule' || !github.event.repository.private }}";
/// Same gate as `perf-and-size-gates`: public events, or a manual full matrix.
const PRIVATE_HEAVY_JOB_IF: &str = "${{ !github.event.repository.private || (github.event_name == 'workflow_dispatch' && inputs.full_matrix) }}";
/// Pull requests must expand too: platform regressions used to merge green and fail
/// only on main or in the nightly run (issue #416).
const PUBLIC_FULL_MATRIX: &str = "!github.event.repository.private && (github.event_name == 'pull_request' || github.event_name == 'push' || github.event_name == 'schedule')";

/// Package test binaries in `cargo test --workspace` name order.
/// `shale-app` sorts before `shale-bench`, so a `bench_suite` failure hid every
/// later crate. `shale-ui` is excluded from that invocation.
const WORKSPACE_BINARIES: &[&str] = &[
    "shale-app",
    "shale-bench",
    "shale-core",
    "shale-mcp",
    "shale-net",
    "shale-providers",
    "shale-store",
];

const MASKED_AFTER_BENCH: &[&str] = &[
    "shale-core",
    "shale-mcp",
    "shale-net",
    "shale-providers",
    "shale-store",
    "shale-ui-lib",
    "shale-ui-ui_interactions",
];

struct Step {
    name: String,
    id: Option<String>,
    if_expr: Option<String>,
    run: String,
}

struct Workflow {
    fmt_job: String,
    test_job: String,
    perf_job: String,
    steps: Vec<Step>,
    render_job: String,
    crons: Vec<String>,
}

#[test]
fn failing_bench_suite_does_not_mask_the_rest_of_ci() {
    let historical = vec![Step {
        name: "Run workspace tests".to_string(),
        id: None,
        if_expr: None,
        run: "\
cargo test --workspace --exclude shale-ui --locked
cargo test -p shale-ui --lib --test ui_interactions --locked
"
        .to_string(),
    }];
    let historical_ran = execute(&historical, &["shale-bench"]);
    assert_eq!(
        historical_ran,
        vec!["shale-app".to_string(), "shale-bench".to_string()],
        "pre-fix script should stop at bench_suite and skip later binaries and shale-ui"
    );
    for binary in MASKED_AFTER_BENCH {
        assert!(
            !historical_ran.iter().any(|ran| ran == binary),
            "historical fixture ran {binary}; the masking model is wrong"
        );
    }
    assert!(
        !historical_ran.iter().any(|ran| ran == "render_screenshots"),
        "historical fixture ran render_screenshots; the masking model is wrong"
    );

    let workflow = parse_workflow(&read_ci_workflow());
    let workspace = step(&workflow, "Run workspace tests");
    let ui = step(&workflow, "Run shale-ui tests");
    assert_eq!(workspace.run.trim(), WORKSPACE_CMD);
    assert_eq!(workspace.id.as_deref(), Some("workspace-tests"));
    assert!(
        workspace.if_expr.is_none(),
        "workspace step must stay a normal failure, got {:?}",
        workspace.if_expr
    );
    assert_eq!(cargo_test_commands(&workspace.run).len(), 1);
    assert_eq!(ui.run.trim(), UI_CMD);
    assert_eq!(ui.if_expr.as_deref(), Some(UI_STEP_IF));
    assert!(
        ui_follows_workspace(UI_STEP_IF, true),
        "a failed workspace step must still run shale-ui"
    );
    assert!(
        !ui_follows_workspace(UI_STEP_IF, false),
        "a skipped or cancelled workspace step must not run shale-ui"
    );
    assert_eq!(cargo_test_commands(&ui.run).len(), 1);
    assert!(
        workflow.test_job.contains("fail-fast: false"),
        "matrix fail-fast must stay disabled"
    );

    let ran = execute_workflow(&workflow, &["shale-bench"]);
    for binary in MASKED_AFTER_BENCH {
        assert!(
            ran.iter().any(|item| item == binary),
            "{binary} did not run after shale-bench failed; ran={ran:?}"
        );
    }

    let ui_failure = execute(&workflow.steps, &["shale-ui-lib"]);
    assert!(
        ui_failure
            .iter()
            .any(|item| item == "shale-ui-ui_interactions"),
        "a shale-ui lib failure must not skip ui_interactions; ran={ui_failure:?}"
    );

    assert!(
        workflow.render_job.contains(SCREENSHOT_CMD),
        "render_screenshots must run under xvfb"
    );
    assert!(
        workflow.render_job.contains(PINNED_TOOLCHAIN),
        "render_screenshots must pin dtolnay/rust-toolchain to a commit, not @stable"
    );
    assert!(
        !workflow
            .render_job
            .contains("dtolnay/rust-toolchain@stable"),
        "render_screenshots still floats on the stable toolchain"
    );
    assert!(
        workflow.render_job.contains(PINNED_TOOLCHAIN_VERSION),
        "render_screenshots must install toolchain 1.100.1"
    );
    assert!(
        workflow.render_job.contains("lvp_icd"),
        "render_screenshots must select the lavapipe ICD"
    );
    assert!(
        installs_apt_package(&workflow.render_job, "mesa-vulkan-drivers"),
        "render_screenshots job must install mesa-vulkan-drivers"
    );
    assert!(
        installs_apt_package(&workflow.render_job, "xvfb"),
        "render_screenshots job must install xvfb"
    );
    assert!(
        !workflow
            .render_job
            .lines()
            .any(|line| line.trim().starts_with("needs:")),
        "render_screenshots must not wait on the test job"
    );
    assert_eq!(
        job_level_if(&workflow.render_job),
        Some(PRIVATE_HEAVY_JOB_IF),
        "render_screenshots must use the same private-repo gate as perf-and-size-gates"
    );
    assert_eq!(
        job_level_if(&workflow.perf_job),
        Some(PRIVATE_HEAVY_JOB_IF),
        "perf-and-size-gates private-repo gate drifted"
    );
    assert_eq!(
        job_level_if(&workflow.test_job),
        Some(PRIVATE_SCHEDULE_SKIP),
        "private nightly schedule must not run the test job"
    );
    assert_eq!(
        job_level_if(&workflow.fmt_job),
        Some(PRIVATE_SCHEDULE_SKIP),
        "private nightly schedule must not run format and clippy"
    );

    assert!(
        workflow.crons.iter().any(|cron| is_at_least_nightly(cron)),
        "expected a daily schedule, got {:?}",
        workflow.crons
    );
    let matrix = workflow
        .test_job
        .lines()
        .find(|line| line.contains("fromJSON("))
        .unwrap_or_else(|| panic!("test job is missing its matrix os expression"));
    assert!(
        matrix.contains(PUBLIC_FULL_MATRIX),
        "pull requests, pushes and nightly runs must use all 3 OSes on a public repo: {matrix}"
    );
    assert!(
        !matrix.contains("|| github.event_name == 'schedule' ||"),
        "ungated schedule expansion would bill macOS and Windows while private: {matrix}"
    );
    assert!(
        matrix.contains("[\"ubuntu-latest\", \"macos-latest\", \"windows-latest\"]"),
        "full matrix must include macOS and Windows: {matrix}"
    );
    assert!(
        matrix.contains("|| '[\"ubuntu-latest\"]'"),
        "pushes and pull requests on a private repo must stay ubuntu-only: {matrix}"
    );
}

#[test]
fn ci_workflow_enforces_pr_and_headline_budget_gates() {
    let yaml = read_ci_workflow();
    let jobs = split_jobs(&yaml);
    let pr_job = job_body(&jobs, "pr-budget-gates");
    let perf_job = job_body(&jobs, "perf-and-size-gates");

    assert_eq!(
        job_level_if(pr_job),
        Some(PRIVATE_SCHEDULE_SKIP),
        "pr-budget-gates must run on pushes/PRs while skipping private nightly schedules"
    );
    assert!(
        pr_job.contains(PINNED_TOOLCHAIN) && pr_job.contains(PINNED_TOOLCHAIN_VERSION),
        "pr-budget-gates must use the pinned Rust toolchain"
    );
    assert!(
        pr_job.contains("shale-bench") && pr_job.contains("--fail-on-budget"),
        "pr-budget-gates must enforce shale-bench ci --fail-on-budget"
    );
    assert!(
        pr_job.contains("--skip-ui-gates") && !perf_job.contains("--skip-ui-gates"),
        "the UI ceilings need optimized code, so only perf-and-size-gates may enforce them"
    );
    assert!(
        !pr_job.contains("--release") && pr_job.contains("shared-key: test-ubuntu-latest"),
        "pr-budget-gates must stay fast: no optimized build and no build cache of its own"
    );
    let perf_ci_cmd = xvfb_command(perf_job);
    for flag in [
        "--messages",
        "--ui-scroll-steps",
        "--ui-token-samples",
        "--ui-keystroke-samples",
    ] {
        assert!(
            !has_token(&perf_ci_cmd, flag),
            "perf-and-size-gates must keep full default sample counts (found {flag} in {perf_ci_cmd})"
        );
    }
    let perf_step = |text: &str| {
        perf_job
            .split("      - name: ")
            .find(|step| step.contains(text))
            .unwrap_or_else(|| panic!("perf-and-size-gates has no step with {text}"))
    };
    assert!(
        perf_step("shale-bench regression --baseline")
            .contains("The baseline is main at ${BASELINE_SHA}, not the base commit"),
        "a comparison with an older main must say so"
    );
    assert!(
        perf_step("name: main-benchmark\n").contains("if: ${{ github.ref == 'refs/heads/main' }}"),
        "only main may upload the benchmark that pull requests are compared with"
    );

    assert!(
        perf_job.contains("--app-gates") && perf_job.contains("--require-app-gates"),
        "perf-and-size-gates must enforce real-binary --app-gates"
    );
    assert!(
        perf_job.contains("--app-log-dir \"${RUNNER_TEMP}/bench-report/app-gate-logs\"")
            && perf_job.contains("path: ${{ runner.temp }}/bench-report")
            && perf_job.contains("if: ${{ !cancelled() }}"),
        "perf-and-size-gates must upload the app gate logs even when a gate fails"
    );
    assert!(
        perf_job.contains("COMP_HEADROOM_MB") && perf_job.contains("LOW_HEADROOM_BYTES"),
        "perf-and-size-gates must track and warn on binary size headroom"
    );
}

/// Without `-noreset`, Xvfb can drop an app that is still connecting (issue #419).
#[test]
fn ci_and_release_run_the_same_app_gates_on_an_xvfb_that_never_resets() {
    let release_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.github/workflows/release.yml");
    let release_yaml = fs::read_to_string(&release_path)
        .unwrap_or_else(|err| panic!("read {}: {err}", release_path.display()))
        .replace("\r\n", "\n");
    let ci_command = xvfb_command(job_body(
        &split_jobs(&read_ci_workflow()),
        "perf-and-size-gates",
    ));
    let release_command = xvfb_command(job_body(&split_jobs(&release_yaml), "perf-gate"));

    assert!(ci_command.contains(" -noreset"), "{ci_command}");
    assert!(ci_command.contains(" --app-gates "), "{ci_command}");
    assert!(ci_command.ends_with(" --fail-on-budget"), "{ci_command}");
    assert_eq!(release_command, ci_command);
}

/// Returns the only `xvfb-run` command of a job as one line.
fn xvfb_command(job: &str) -> String {
    let joined = job.replace("\\\n", " ");
    let mut commands = joined
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("xvfb-run "));
    let command = commands.next().expect("job must start Xvfb");
    assert!(commands.next().is_none(), "expected one xvfb-run command");
    command.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `fuzz/` is outside the workspace, so only fuzz.yml notices when a parser crate
/// breaks it. The cheap replay must run before merge, the long smoke run must not.
#[test]
fn fuzz_workflow_replays_corpora_on_parser_pull_requests() {
    let yaml = read_workflow("fuzz.yml");
    let header = yaml.split("\njobs:").next().unwrap_or(&yaml);
    let pull_request = header
        .split_once("\n  pull_request:\n")
        .expect("fuzz.yml must run on pull requests")
        .1
        .split("\n  schedule:")
        .next()
        .unwrap_or_default();
    for path in [
        "fuzz/**",
        "crates/shale-core/**",
        "crates/shale-store/**",
        "crates/shale-providers/**",
        "crates/shale-mcp/**",
    ] {
        assert!(
            pull_request.contains(&format!("      - \"{path}\"")),
            "fuzz.yml pull_request filter is missing {path}: {pull_request}"
        );
    }

    let jobs = split_jobs(&yaml);
    assert_eq!(
        job_level_if(job_body(&jobs, "corpus-replay")),
        Some(PRIVATE_SCHEDULE_SKIP),
        "corpus-replay must run on pull requests"
    );
    assert!(
        job_level_if(job_body(&jobs, "libfuzzer-smoke"))
            .is_some_and(|expr| expr.contains("github.event_name != 'pull_request' && (")),
        "the long libFuzzer smoke run must stay off pull requests"
    );
}

fn read_ci_workflow() -> String {
    read_workflow("ci.yml")
}

fn read_workflow(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../.github/workflows")
        .join(name);
    fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("read {}: {err}", path.display()))
        .replace("\r\n", "\n")
}

fn parse_workflow(yaml: &str) -> Workflow {
    let jobs = split_jobs(yaml);
    let fmt_job = job_body(&jobs, "fmt-and-clippy");
    let test_job = job_body(&jobs, "test");
    let perf_job = job_body(&jobs, "perf-and-size-gates");
    let render_job = job_body(&jobs, "render-screenshots");
    let header = yaml.split("\njobs:").next().unwrap_or(yaml);
    Workflow {
        steps: parse_steps(test_job),
        fmt_job: fmt_job.to_string(),
        test_job: test_job.to_string(),
        perf_job: perf_job.to_string(),
        render_job: render_job.to_string(),
        crons: schedule_crons(header),
    }
}

fn job_body<'a>(jobs: &'a [(String, String)], id: &str) -> &'a str {
    jobs.iter()
        .find(|(job_id, _)| job_id == id)
        .unwrap_or_else(|| panic!("missing job {id}"))
        .1
        .as_str()
}

fn step<'a>(workflow: &'a Workflow, name: &str) -> &'a Step {
    workflow
        .steps
        .iter()
        .find(|step| step.name == name)
        .unwrap_or_else(|| panic!("missing step {name}"))
}

fn split_jobs(yaml: &str) -> Vec<(String, String)> {
    let mut lines = yaml.lines();
    for line in lines.by_ref() {
        if line == "jobs:" {
            break;
        }
    }
    let mut jobs = Vec::new();
    let mut current_id: Option<String> = None;
    let mut body: Vec<&str> = Vec::new();
    for line in lines {
        if is_job_header(line) {
            if let Some(id) = current_id.take() {
                jobs.push((id, body.join("\n")));
                body.clear();
            }
            let id = line.trim().trim_end_matches(':').to_string();
            current_id = Some(id);
        } else if current_id.is_some() {
            body.push(line);
        }
    }
    if let Some(id) = current_id {
        jobs.push((id, body.join("\n")));
    }
    jobs
}

fn is_job_header(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("  ") else {
        return false;
    };
    if rest.starts_with(' ') || rest.starts_with('#') || rest.is_empty() {
        return false;
    }
    let trimmed = line.trim_end();
    trimmed.ends_with(':') && !trimmed.contains(": ")
}

fn parse_steps(job: &str) -> Vec<Step> {
    let lines: Vec<&str> = job.lines().collect();
    let mut steps = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let Some(first) = lines[index].strip_prefix("      - ") else {
            index += 1;
            continue;
        };
        let mut block = vec![first.to_string()];
        index += 1;
        while index < lines.len() && !lines[index].starts_with("      - ") {
            if is_job_level_key(lines[index]) {
                break;
            }
            block.push(lines[index].to_string());
            index += 1;
        }
        steps.push(parse_step(&block));
    }
    steps
}

fn is_job_level_key(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("    ") else {
        return false;
    };
    !rest.is_empty() && !rest.starts_with(' ') && !rest.starts_with('#')
}

fn parse_step(block: &[String]) -> Step {
    let mut name = String::new();
    let mut id = None;
    let mut if_expr = None;
    let mut run = String::new();
    let mut index = 0;
    while index < block.len() {
        let trimmed = block[index].trim();
        if let Some(value) = trimmed.strip_prefix("name:") {
            name = unquote(value.trim()).to_string();
        } else if let Some(value) = trimmed.strip_prefix("id:") {
            id = Some(unquote(value.trim()).to_string());
        } else if let Some(value) = trimmed.strip_prefix("if:") {
            if_expr = Some(value.trim().to_string());
        } else if let Some(value) = trimmed.strip_prefix("run:") {
            let value = value.trim();
            match value {
                "|" | "|-" | ">" | ">-" => {
                    let mut script = String::new();
                    index += 1;
                    while index < block.len() {
                        let line = &block[index];
                        if line.trim().is_empty() {
                            script.push('\n');
                            index += 1;
                            continue;
                        }
                        let Some(stripped) = line.strip_prefix("          ") else {
                            break;
                        };
                        script.push_str(stripped);
                        script.push('\n');
                        index += 1;
                    }
                    run = script;
                    continue;
                }
                other => run = unquote(other).to_string(),
            }
        }
        index += 1;
    }
    Step {
        name,
        id,
        if_expr,
        run,
    }
}

fn job_level_if(job: &str) -> Option<&str> {
    job.lines().find_map(|line| {
        let rest = line.strip_prefix("    if:")?;
        if rest.starts_with(" if:") {
            return None;
        }
        Some(rest.trim())
    })
}

fn schedule_crons(header: &str) -> Vec<String> {
    header
        .lines()
        .filter_map(|line| line.trim().strip_prefix("- cron:"))
        .map(|value| unquote(value.trim()).to_string())
        .collect()
}

fn unquote(value: &str) -> &str {
    let bytes = value.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return &value[1..value.len() - 1];
        }
    }
    value
}

fn is_always(expr: &str) -> bool {
    let compact: String = expr.chars().filter(|ch| !ch.is_whitespace()).collect();
    compact == "always()" || compact == "${{always()}}"
}

fn is_at_least_nightly(cron: &str) -> bool {
    let fields: Vec<&str> = cron.split_whitespace().collect();
    fields.len() == 5 && fields[2] == "*" && fields[4] == "*"
}

fn execute_workflow(workflow: &Workflow, failing: &[&str]) -> Vec<String> {
    let mut ran = execute(&workflow.steps, failing);
    if render_job_runs_independently(&workflow.render_job) {
        ran.push("render_screenshots".to_string());
    }
    ran
}

fn installs_apt_package(job: &str, package: &str) -> bool {
    job.lines()
        .any(|line| line.trim().trim_end_matches('\\').trim() == package)
}

fn render_job_runs_independently(job: &str) -> bool {
    job.contains(SCREENSHOT_CMD)
        && job.contains("lvp_icd")
        && !job.lines().any(|line| line.trim().starts_with("needs:"))
}

fn execute(steps: &[Step], failing: &[&str]) -> Vec<String> {
    let mut ran = Vec::new();
    let mut prior_step_failed = false;
    let mut workspace_ran = false;
    for step in steps {
        if !step_runs(step, prior_step_failed, workspace_ran) {
            continue;
        }
        if step.id.as_deref() == Some("workspace-tests") {
            workspace_ran = true;
        }
        let mut step_failed = false;
        for cmd in cargo_test_commands(&step.run) {
            let no_fail_fast = has_token(&cmd, "--no-fail-fast");
            let mut command_failed = false;
            for binary in suite_binaries(&cmd) {
                ran.push(binary.to_string());
                if failing.contains(&binary) {
                    command_failed = true;
                    if !no_fail_fast {
                        break;
                    }
                }
            }
            if command_failed {
                step_failed = true;
                break;
            }
        }
        if step_failed {
            prior_step_failed = true;
        }
    }
    ran
}

fn step_runs(step: &Step, prior_step_failed: bool, workspace_ran: bool) -> bool {
    match step.if_expr.as_deref() {
        Some(expr) if continues_after_workspace_failure(expr) => workspace_ran,
        Some(expr) if is_always(expr) => true,
        Some(_) | None => !prior_step_failed,
    }
}

fn continues_after_workspace_failure(expr: &str) -> bool {
    let compact: String = expr.chars().filter(|ch| !ch.is_whitespace()).collect();
    compact.contains("!cancelled()") && compact.contains("steps.workspace-tests.outcome!='skipped'")
}

fn ui_follows_workspace(expr: &str, workspace_ran: bool) -> bool {
    continues_after_workspace_failure(expr) && workspace_ran
}

fn cargo_test_commands(script: &str) -> Vec<String> {
    script
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter(|line| line.starts_with("cargo test"))
        .map(ToString::to_string)
        .collect()
}

fn suite_binaries(cmd: &str) -> Vec<&'static str> {
    let excludes_ui = has_adjacent(cmd, "--exclude", "shale-ui");
    let package_ui =
        has_adjacent(cmd, "-p", "shale-ui") || has_adjacent(cmd, "--package", "shale-ui");
    if has_adjacent(cmd, "--test", "render_screenshots") {
        return vec!["render_screenshots"];
    }
    if has_token(cmd, "--workspace") && excludes_ui {
        return WORKSPACE_BINARIES.to_vec();
    }
    if package_ui && has_token(cmd, "--lib") && has_adjacent(cmd, "--test", "ui_interactions") {
        return vec!["shale-ui-lib", "shale-ui-ui_interactions"];
    }
    vec!["unrecognized-cargo-test"]
}

fn has_token(cmd: &str, token: &str) -> bool {
    cmd.split_whitespace().any(|part| part == token)
}

fn has_adjacent(cmd: &str, flag: &str, value: &str) -> bool {
    let tokens: Vec<&str> = cmd.split_whitespace().collect();
    tokens
        .windows(2)
        .any(|pair| pair[0] == flag && pair[1] == value)
}
