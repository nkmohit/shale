//! Release builds must keep panics recoverable (issue 438).

use super::*;

const CI_WORKFLOW: &str = include_str!("../../../../.github/workflows/ci.yml");

#[test]
fn release_profile_unwinds_on_panic() {
    let manifest = read_repo_normalized("Cargo.toml");
    let release_profile = manifest
        .split_once("[profile.release]")
        .expect("release profile present")
        .1
        .split("\n[")
        .next()
        .expect("release profile body");
    let strategy = release_profile
        .lines()
        .find_map(|line| line.trim().strip_prefix("panic"))
        .expect("the release panic strategy is stated explicitly")
        .trim_start_matches([' ', '='])
        .trim();
    assert_eq!(strategy, "\"unwind\"");
}

#[test]
fn workflows_do_not_strip_unwind_tables() {
    for workflow in [CI_WORKFLOW, RELEASE_WORKFLOW] {
        assert!(!workflow.contains("force-unwind-tables"));
        assert!(!workflow.contains("panic=abort"));
    }
}
