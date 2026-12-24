//! Regression for issue #89.
//!
//! The workspace used to advertise `rust-version = "1.88"` while CI floated on
//! `dtolnay/rust-toolchain@stable`. The pinned gpui-kit revision does not build
//! on that range:
//!
//! - Cargo 1.98 and older skip `gpui-component-macros` because
//!   `default-features = false` cannot override a workspace dependency in an
//!   edition 2024 package. Resolution then fails with
//!   `no matching package named gpui-component-macros`.
//! - Rust 1.99 resolves that manifest, but `gpui-macros` 0.3.0 calls
//!   `str::trim_prefix`, which is unstable until 1.100.0.
//!
//! `cargo +1.100.0 check --workspace --locked` is the first release that
//! succeeds. Development and CI pin 1.100.1 through `rust-toolchain.toml`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;
use std::path::{Path, PathBuf};

/// First rustc for which `cargo check --workspace --locked` succeeds.
const CHECK_FLOOR: RustVersion = RustVersion {
    major: 1,
    minor: 100,
    patch: 0,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct RustVersion {
    major: u64,
    minor: u64,
    patch: u64,
}

#[test]
fn workspace_msrv_and_pinned_toolchain_can_build_gpui_kit() {
    let root = workspace_root();
    let cargo_toml = read(&root.join("Cargo.toml"));
    let toolchain_toml = read(&root.join("rust-toolchain.toml"));
    let ci = read(&root.join(".github/workflows/ci.yml"));
    let release = read(&root.join(".github/workflows/release.yml"));
    let contributing = read(&root.join("CONTRIBUTING.md"));
    let readme = read(&root.join("README.md"));

    let msrv_raw = unique_assignment(&cargo_toml, "rust-version").expect("workspace rust-version");
    let channel = unique_assignment(&toolchain_toml, "channel").expect("toolchain channel");
    let msrv = parse_version(&msrv_raw).expect("parse rust-version");
    let pinned = parse_version(&channel).expect("parse toolchain channel");

    assert!(
        msrv >= CHECK_FLOOR,
        "rust-version {msrv_raw} is below 1.100.0; Cargo 1.98 cannot resolve gpui-component-macros and Rust 1.99 cannot compile gpui-macros"
    );
    assert!(
        pinned >= msrv,
        "rust-toolchain channel {channel} is older than rust-version {msrv_raw}"
    );
    assert!(
        toolchain_toml.contains("rustfmt") && toolchain_toml.contains("clippy"),
        "rust-toolchain.toml should install rustfmt and clippy for local checks"
    );

    for (name, workflow) in [("ci.yml", &ci), ("release.yml", &release)] {
        assert!(
            !workflow.contains("dtolnay/rust-toolchain@stable"),
            "{name} still floats on the stable toolchain"
        );
        assert!(
            !workflow.contains("toolchain: stable") && !workflow.contains("toolchain: \"stable\""),
            "{name} still installs the floating stable compiler"
        );
    }

    let mut saw_pin = false;
    for (job, body) in workflow_jobs(&ci) {
        let steps = toolchain_steps(body);
        if steps.is_empty() {
            continue;
        }
        let expected = if job == "msrv" {
            msrv_raw.as_str()
        } else {
            saw_pin = true;
            channel.as_str()
        };
        assert_resolved(&format!("ci.yml job {job}"), &steps, expected);
    }
    assert!(
        saw_pin,
        "ci.yml never installs the pinned toolchain {channel}"
    );
    assert_resolved("release.yml", &toolchain_steps(&release), channel.as_str());

    let msrv_job = workflow_job(&ci, "msrv");
    let perf_job = workflow_job(&ci, "perf-and-size-gates");
    let private_gate = "if: ${{ !github.event.repository.private || (github.event_name == 'workflow_dispatch' && inputs.full_matrix) }}";
    assert!(
        msrv_job.contains(private_gate),
        "MSRV job must use the same private-repo gate as perf-and-size-gates"
    );
    assert!(
        perf_job.contains(private_gate),
        "perf-and-size-gates lost its private-repo gate"
    );

    let env_at = msrv_job.find("\n    env:\n").expect("MSRV job env");
    let steps_at = msrv_job.find("\n    steps:\n").expect("MSRV job steps");
    assert!(
        env_at < steps_at,
        "RUSTUP_TOOLCHAIN must be set on jobs.msrv.env, before steps, so rust-cache uses the MSRV"
    );
    assert!(
        msrv_job[env_at..steps_at].contains(&format!("RUSTUP_TOOLCHAIN: \"{msrv_raw}\"")),
        "MSRV job env must pin RUSTUP_TOOLCHAIN to {msrv_raw}"
    );
    assert!(
        msrv_job.contains("cargo check --workspace --locked"),
        "MSRV job must check the workspace on the minimum compiler"
    );

    for (name, doc) in [("CONTRIBUTING.md", &contributing), ("README.md", &readme)] {
        assert!(
            doc.contains(&msrv_raw),
            "{name} does not mention the {msrv_raw} MSRV"
        );
        assert!(
            doc.contains(&channel),
            "{name} does not mention the pinned {channel} toolchain"
        );
    }
}

fn assert_resolved(label: &str, steps: &[(String, Option<String>)], expected: &str) {
    assert!(
        !steps.is_empty(),
        "{label} does not install a Rust toolchain"
    );
    for (action_ref, explicit) in steps {
        let resolved = resolved_toolchain(action_ref, explicit.as_deref());
        assert_eq!(
            resolved, expected,
            "{label} resolved rust-toolchain@{action_ref} to {resolved}"
        );
    }
}

fn resolved_toolchain(action_ref: &str, explicit: Option<&str>) -> String {
    let sha_pin = action_ref.len() == 40 && action_ref.chars().all(|ch| ch.is_ascii_hexdigit());
    assert!(
        sha_pin,
        "dtolnay/rust-toolchain@{action_ref} must be a 40-character commit SHA with an explicit toolchain input"
    );
    explicit
        .unwrap_or_else(|| {
            panic!("SHA-pinned dtolnay/rust-toolchain@{action_ref} must set with: toolchain")
        })
        .to_string()
}

fn toolchain_steps(workflow: &str) -> Vec<(String, Option<String>)> {
    let lines: Vec<&str> = workflow.lines().collect();
    let mut steps = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let Some(rest) = line.trim().strip_prefix("- uses: dtolnay/rust-toolchain@") else {
            continue;
        };
        let action_ref = rest.split_whitespace().next().unwrap_or(rest).to_string();
        let indent = leading_spaces(line);
        let mut explicit = None;
        for next in lines.iter().skip(idx + 1) {
            if next.trim().is_empty() {
                continue;
            }
            if leading_spaces(next) <= indent {
                break;
            }
            if let Some(value) = next.trim().strip_prefix("toolchain:") {
                explicit = Some(unquote(value.trim()));
            }
        }
        steps.push((action_ref, explicit));
    }
    steps
}

fn workflow_jobs(workflow: &str) -> Vec<(&str, &str)> {
    let jobs_at = workflow.find("\njobs:\n").expect("workflow jobs");
    let rest = &workflow[jobs_at + "\njobs:\n".len()..];
    let mut starts = Vec::new();
    let mut cursor = 0;
    for line in rest.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\n', '\r']);
        let header = bare.trim();
        let key = header.trim_end_matches(':');
        let is_job = bare.starts_with("  ")
            && !bare.starts_with("   ")
            && header.ends_with(':')
            && !key.is_empty()
            && key
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_');
        if is_job {
            starts.push(cursor);
        }
        cursor += line.len();
    }
    starts
        .iter()
        .enumerate()
        .map(|(idx, start)| {
            let end = starts.get(idx + 1).copied().unwrap_or(rest.len());
            let header = rest[*start..end].lines().next().unwrap_or("");
            let key = header.trim().trim_end_matches(':');
            (key, &rest[*start..end])
        })
        .collect()
}

fn workflow_job<'a>(workflow: &'a str, key: &str) -> &'a str {
    workflow_jobs(workflow)
        .into_iter()
        .find(|(job, _)| *job == key)
        .unwrap_or_else(|| panic!("missing job {key}"))
        .1
}

fn leading_spaces(line: &str) -> usize {
    line.chars().take_while(|ch| *ch == ' ').count()
}

fn unquote(value: &str) -> String {
    value.trim_matches('"').trim_matches('\'').to_string()
}

#[expect(clippy::disallowed_methods, reason = "a test may read the sources")]
fn workspace_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("shale-core lives in crates/ under the workspace")
        .to_path_buf();
    assert!(
        root.join("Cargo.toml").is_file(),
        "workspace manifest missing above the crate"
    );
    root
}

#[expect(clippy::disallowed_methods, reason = "a test may read the sources")]
fn read(path: &Path) -> String {
    fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()))
        .replace("\r\n", "\n")
}

fn unique_assignment(text: &str, key: &str) -> Result<String, String> {
    let prefix = format!("{key} = \"");
    let mut found = None;
    for (idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        let Some(rest) = trimmed.strip_prefix(&prefix) else {
            continue;
        };
        let value = rest
            .split('"')
            .next()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("line {}: invalid {key}", idx + 1))?;
        if found.is_some() {
            return Err(format!("duplicate {key}"));
        }
        found = Some(value.to_string());
    }
    found.ok_or_else(|| format!("missing {key}"))
}

fn parse_version(raw: &str) -> Result<RustVersion, String> {
    let mut parts = raw.split('.');
    let major = parse_component(parts.next(), raw, "major")?;
    let minor = parse_component(parts.next(), raw, "minor")?;
    let patch = match parts.next() {
        Some(part) => parse_component(Some(part), raw, "patch")?,
        None => 0,
    };
    if parts.next().is_some() {
        return Err(format!("too many components in {raw}"));
    }
    Ok(RustVersion {
        major,
        minor,
        patch,
    })
}

fn parse_component(part: Option<&str>, raw: &str, label: &str) -> Result<u64, String> {
    let Some(part) = part else {
        return Err(format!("missing {label} in {raw}"));
    };
    part.parse::<u64>()
        .map_err(|err| format!("{label} in {raw}: {err}"))
}
