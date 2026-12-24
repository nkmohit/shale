//! Regression coverage for issue 145: license policy is enforced, release
//! artifacts carry third-party notices, and GitHub Actions are pinned to
//! commit SHAs.

use std::fs;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[expect(clippy::disallowed_methods, reason = "a test may read the sources")]
fn read_repo(rel: &str) -> String {
    let path = repo_root().join(rel);
    fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("read {rel}: {err}"))
        .replace("\r\n", "\n")
}

fn section<'a>(text: &'a str, name: &str) -> &'a str {
    let header = format!("[{name}]");
    let start = text
        .find(&header)
        .unwrap_or_else(|| panic!("missing [{name}]"));
    let after = &text[start + header.len()..];
    match after.find("\n[") {
        Some(end) => &after[..end],
        None => after,
    }
}

fn bracket_array(text: &str, key: &str) -> Vec<String> {
    let marker = format!("{key} = [");
    let start = text
        .find(&marker)
        .unwrap_or_else(|| panic!("missing {key} array"));
    let after = &text[start + marker.len()..];
    let end = after
        .find(']')
        .unwrap_or_else(|| panic!("unterminated {key} array"));
    quoted(&after[..end])
}

fn quoted(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(start) = rest.find('"') {
        rest = &rest[start + 1..];
        let Some(end) = rest.find('"') else {
            break;
        };
        out.push(rest[..end].to_string());
        rest = &rest[end + 1..];
    }
    out
}

fn is_forbidden(license: &str) -> bool {
    let id = license.split_whitespace().next().unwrap_or(license);
    let upper = id.to_ascii_uppercase();
    upper.starts_with("GPL-")
        || upper.starts_with("AGPL-")
        || upper.starts_with("LGPL-")
        || upper.starts_with("SSPL-")
}

/// Returns whether the workflow installs `"1.100.1"` and `"1.100.0"`.
///
/// Every `dtolnay/rust-toolchain@` step must be one of those two quoted
/// versions. A floating `stable` channel is rejected.
fn toolchain_versions(workflow: &str, label: &str) -> (bool, bool) {
    let lines: Vec<&str> = workflow.lines().collect();
    let mut saw_known_good = false;
    let mut saw_msrv = false;
    let mut saw_any = false;
    for (idx, line) in lines.iter().enumerate() {
        if !line.contains("dtolnay/rust-toolchain@") {
            continue;
        }
        saw_any = true;
        let spec = line.split("dtolnay/rust-toolchain@").nth(1).unwrap_or("");
        let sha = spec.split('#').next().unwrap_or("").trim();
        assert_eq!(
            sha.len(),
            40,
            "{label}:{} rust-toolchain action must be pinned to a commit SHA",
            idx + 1
        );
        assert!(
            sha.chars().all(|c| c.is_ascii_hexdigit()),
            "{label}:{} rust-toolchain pin is not a commit SHA",
            idx + 1
        );
        let end = (idx + 6).min(lines.len());
        let window = lines[idx..end].join("\n");
        let known_good = window.contains("toolchain: \"1.100.1\"");
        let msrv = window.contains("toolchain: \"1.100.0\"");
        assert!(
            known_good || msrv,
            "{label}:{} rust-toolchain step must set toolchain: \"1.100.1\" or \"1.100.0\"",
            idx + 1
        );
        assert!(
            !window.contains("toolchain: stable"),
            "{label}:{} rust-toolchain step must not float on stable",
            idx + 1
        );
        saw_known_good |= known_good;
        saw_msrv |= msrv;
    }
    assert!(saw_any, "{label} must install a Rust toolchain");
    (saw_known_good, saw_msrv)
}

fn assert_actions_pinned(workflow: &str, label: &str) {
    for (idx, line) in workflow.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            continue;
        }
        let Some(rest) = trimmed
            .strip_prefix("- uses:")
            .or_else(|| trimmed.strip_prefix("uses:"))
        else {
            continue;
        };
        let spec = rest.split('#').next().unwrap_or("").trim();
        let Some((_, sha)) = spec.rsplit_once('@') else {
            panic!("{label}:{} action is not pinned: {spec}", idx + 1);
        };
        assert_eq!(sha.len(), 40, "{label}:{} pin {spec}", idx + 1);
        assert!(
            sha.chars().all(|c| c.is_ascii_hexdigit()),
            "{label}:{} pin {spec} is not a commit SHA",
            idx + 1
        );
    }
}

#[test]
fn forbidden_license_detector_flags_gpl_family() {
    let sample = "\
[licenses]
allow = [
    \"MIT\",
    \"GPL-3.0-only\",
    \"AGPL-3.0-or-later\",
    \"SSPL-1.0\",
]
";
    let allow = bracket_array(section(sample, "licenses"), "allow");
    assert!(allow.iter().any(|id| id == "GPL-3.0-only"));
    assert!(allow.iter().any(|id| is_forbidden(id)));
    assert!(!is_forbidden("Apache-2.0"));
    assert!(!is_forbidden("MPL-2.0"));
    assert!(!is_forbidden("MIT"));
}

#[test]
fn copyleft_licenses_are_not_allow_listed() {
    let deny = read_repo("deny.toml");
    let about = read_repo("about.toml");
    assert!(
        deny.contains("GPL"),
        "deny.toml must name the GPL rejection"
    );
    assert!(
        deny.contains("AGPL"),
        "deny.toml must name the AGPL rejection"
    );
    assert!(
        deny.contains("SSPL"),
        "deny.toml must name the SSPL rejection"
    );

    let allow = bracket_array(section(&deny, "licenses"), "allow");
    for required in [
        "Apache-2.0",
        "MIT",
        "BSD-2-Clause",
        "BSD-3-Clause",
        "ISC",
        "Zlib",
        "BSL-1.0",
        "MPL-2.0",
    ] {
        assert!(allow.iter().any(|id| id == required), "missing {required}");
    }
    assert!(
        allow.iter().all(|id| !is_forbidden(id)),
        "allow list contains a forbidden license: {allow:?}"
    );

    let accepted = bracket_array(&about, "accepted");
    assert!(
        accepted.iter().all(|id| !is_forbidden(id)),
        "about.toml accepts a forbidden license: {accepted:?}"
    );

    let sources = section(&deny, "sources");
    assert!(sources.contains("unknown-registry = \"deny\""));
    assert!(sources.contains("unknown-git = \"deny\""));
    assert!(sources.contains("https://github.com/rust-lang/crates.io-index"));
    assert!(sources.contains("https://github.com/longbridge/gpui-kit"));
}

#[test]
fn cargo_deny_job_runs_full_check() {
    let ci = read_repo(".github/workflows/ci.yml");
    assert!(
        ci.lines().any(|line| line.trim()
            == "run: cargo deny check -D advisory-not-detected licenses advisories bans sources"),
        "CI must run every cargo-deny check and reject stale advisory exemptions"
    );
    let installer = read_repo("packaging/scripts/install-pinned-crate-tool.sh");
    assert!(installer.contains("f035cdae94653ba549241b4ef9e442b35649e9f7f5c1ee462381571763a9ff8c"));
    assert!(installer.contains("3ad1e94ea1e63d69d1961f4fb15ccbbe9575d906111f96d2cb4dce6df48f71b4"));
    assert!(ci.contains("install-pinned-crate-tool.sh cargo-deny"));
}

#[test]
fn actions_are_pinned_to_commit_shas() {
    let ci = read_repo(".github/workflows/ci.yml");
    let release = read_repo(".github/workflows/release.yml");
    assert_actions_pinned(&ci, "ci.yml");
    assert_actions_pinned(&release, "release.yml");
    let (ci_known_good, ci_msrv) = toolchain_versions(&ci, "ci.yml");
    assert!(
        ci_known_good,
        "ci.yml must install the known-good compiler toolchain: \"1.100.1\""
    );
    assert!(
        ci_msrv,
        "ci.yml must install the MSRV compiler toolchain: \"1.100.0\""
    );
    let (release_known_good, _) = toolchain_versions(&release, "release.yml");
    assert!(
        release_known_good,
        "release.yml must install the known-good compiler toolchain: \"1.100.1\""
    );

    let dependabot = read_repo(".github/dependabot.yml");
    assert!(dependabot.contains("package-ecosystem: cargo"));
    assert!(dependabot.contains("package-ecosystem: github-actions"));
}

/// Issue 538: `fuzz/` is a separate workspace, so the root lockfile, deny check,
/// and Dependabot entry do not cover it.
#[test]
fn fuzz_dependencies_are_locked_and_checked() {
    let ignored = read_repo("fuzz/.gitignore");
    assert!(
        !ignored.lines().any(|line| line.contains("Cargo.lock")),
        "fuzz/Cargo.lock must be committed"
    );
    assert!(read_repo("fuzz/Cargo.lock").contains("name = \"libfuzzer-sys\""));

    let fuzz = read_repo(".github/workflows/fuzz.yml");
    assert_actions_pinned(&fuzz, "fuzz.yml");
    for line in fuzz.lines().map(str::trim) {
        if line.starts_with("run: cargo ")
            && line.contains("--manifest-path fuzz/Cargo.toml")
            && !line.contains("cargo fmt")
        {
            assert!(
                line.contains("--locked"),
                "fuzz.yml: missing --locked: {line}"
            );
        }
        if line.contains("install cargo-fuzz") {
            assert!(
                line.contains("--version ") && line.contains("--locked"),
                "fuzz.yml: cargo-fuzz is not pinned: {line}"
            );
        }
    }

    let ci = read_repo(".github/workflows/ci.yml");
    assert!(ci.contains("cargo deny --manifest-path fuzz/Cargo.toml"));
    let dependabot = read_repo(".github/dependabot.yml");
    let covers = |directory: &str| dependabot.lines().any(|line| line.trim() == directory);
    assert!(covers("- /") && covers("- /fuzz"));
}

#[test]
fn release_artifacts_include_third_party_notices() {
    let release = read_repo(".github/workflows/release.yml");
    let wxs = read_repo("packaging/windows/shale.wxs");
    let template = read_repo("packaging/licenses/about.hbs");

    assert!(release.contains("cargo about generate"));
    assert!(release.contains("Contents/Resources/THIRD_PARTY_LICENSES"));
    assert!(release.contains("${STAGE}/THIRD_PARTY_LICENSES"));
    assert!(release.contains("$stage/THIRD_PARTY_LICENSES"));
    assert!(release.contains("ThirdPartyLicensesPath="));
    assert!(release.contains("pattern: release-*"));
    assert!(wxs.contains("$(var.ThirdPartyLicensesPath)"));
    assert!(template.contains("{{{text}}}"));
    assert!(template.contains("{{{name}}}"));
    // Data files are not crates, so cargo-about does not list their licenses.
    assert!(template.contains("Copyright 2002-2019 Adobe"));
}

#[test]
fn appimage_bundles_library_license_files() {
    let script = read_repo("packaging/linux/build-appimage.sh");
    assert!(script.contains("THIRD_PARTY_LICENSES not found or empty"));
    assert!(script.contains("usr/share/licenses/THIRD_PARTY_LICENSES"));
    assert!(script.contains("usr/share/licenses/bundled"));
    assert!(script.contains(".copyright"));
    assert!(script.contains("copy_bundled_library_notice"));
    assert!(script.contains("libxkbcommon.so.*"));
}
