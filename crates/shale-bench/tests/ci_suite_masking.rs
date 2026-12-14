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

use std::fs;
use std::path::PathBuf;

const WORKSPACE_CMD: &str = "cargo test --workspace --exclude shale-ui --no-fail-fast --locked";
const UI_CMD: &str = "cargo test -p shale-ui --lib --test ui_interactions --no-fail-fast --locked";
const SCREENSHOT_CMD: &str =
    "xvfb-run -a cargo test -p shale-ui --test render_screenshots --locked";

/// Package test binaries in `cargo test --workspace` name order.
/// `shale-app` sorts before `shale-bench`, so a `bench_suite` failure hid every
/// later crate. `shale-ui` is excluded from that invocation.
const WORKSPACE_BINARIES: &[&str] = &[
    "shale-app",
    "shale-bench",
    "shale-core",
    "shale-mcp",
    "shale-providers",
    "shale-store",
];

const MASKED_AFTER_BENCH: &[&str] = &[
    "shale-core",
    "shale-mcp",
    "shale-providers",
    "shale-store",
    "shale-ui-lib",
    "shale-ui-ui_interactions",
    "render_screenshots",
];

struct Step {
    name: String,
    if_expr: Option<String>,
    run: String,
}

struct Workflow {
    test_job: String,
    steps: Vec<Step>,
    render_job: String,
    crons: Vec<String>,
}

#[test]
fn failing_bench_suite_does_not_mask_the_rest_of_ci() {
    let historical = vec![Step {
        name: "Run workspace tests".to_string(),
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

    let workflow = parse_workflow(&read_ci_workflow());
    let workspace = step(&workflow, "Run workspace tests");
    let ui = step(&workflow, "Run shale-ui tests");
    assert_eq!(workspace.run.trim(), WORKSPACE_CMD);
    assert!(
        workspace.if_expr.is_none(),
        "workspace step must stay a normal failure, got {:?}",
        workspace.if_expr
    );
    assert_eq!(cargo_test_commands(&workspace.run).len(), 1);
    assert_eq!(ui.run.trim(), UI_CMD);
    assert!(
        ui.if_expr.as_deref().is_some_and(is_always),
        "shale-ui step must be `if: always()` so bash -e cannot skip it, got {:?}",
        ui.if_expr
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
    assert!(
        !workflow.render_job.contains("repository.private"),
        "render_screenshots must run on private-repo pull requests"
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
        matrix.contains("github.event_name == 'schedule'"),
        "nightly schedule must select the full OS matrix: {matrix}"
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

fn read_ci_workflow() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.github/workflows/ci.yml");
    fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()))
}

fn parse_workflow(yaml: &str) -> Workflow {
    let jobs = split_jobs(yaml);
    let test_job = job_body(&jobs, "test");
    let render_job = job_body(&jobs, "render-screenshots");
    let header = yaml.split("\njobs:").next().unwrap_or(yaml);
    Workflow {
        steps: parse_steps(test_job),
        test_job: test_job.to_string(),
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
    let mut if_expr = None;
    let mut run = String::new();
    let mut index = 0;
    while index < block.len() {
        let trimmed = block[index].trim();
        if let Some(value) = trimmed.strip_prefix("name:") {
            name = unquote(value.trim()).to_string();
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
    Step { name, if_expr, run }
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
    for step in steps {
        if !step_runs(step.if_expr.as_deref(), prior_step_failed) {
            continue;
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

fn step_runs(if_expr: Option<&str>, prior_step_failed: bool) -> bool {
    match if_expr {
        Some(expr) if is_always(expr) => true,
        Some(_) | None => !prior_step_failed,
    }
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
