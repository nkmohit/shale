//! Regression tests validating consistency between `AGENTS.md`, `CLAUDE.md`,
//! `CONTRIBUTING.md`, `.gitignore`, `scripts/setup-vendor.sh`, `Cargo.toml`,
//! and `Cargo.lock`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("shale-app must live under <workspace>/crates/shale-app")
        .to_path_buf()
}

fn read_normalized(path: &Path) -> String {
    fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()))
        .replace("\r\n", "\n")
}

fn extract_shell_var(script: &str, name: &str) -> String {
    let prefix = format!("{name}=\"");
    script
        .lines()
        .find_map(|line| {
            line.strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix('"'))
        })
        .unwrap_or_else(|| panic!("missing shell variable `{name}` in scripts/setup-vendor.sh"))
        .to_owned()
}

fn extract_cargo_toml_gpui_kit_rev(cargo_toml: &str) -> String {
    cargo_toml
        .lines()
        .find(|line| line.trim_start().starts_with("gpui-kit"))
        .and_then(|line| {
            let after_rev = line.split("rev").nth(1)?;
            let after_quote = after_rev.split('"').nth(1)?;
            Some(after_quote.to_owned())
        })
        .expect("failed to parse gpui-kit rev from Cargo.toml")
}

fn extract_cargo_lock_gpui_kit_rev(cargo_lock: &str) -> String {
    let mut in_pkg = false;
    for line in cargo_lock.lines() {
        if line == "[[package]]" {
            in_pkg = false;
        } else if line == r#"name = "gpui-kit""# {
            in_pkg = true;
        } else if in_pkg
            && line.starts_with("source = ")
            && let Some(hash_idx) = line.rfind('#')
        {
            let rev = line[hash_idx + 1..].trim_end_matches('"');
            if !rev.is_empty() {
                return rev.to_owned();
            }
        }
    }
    panic!("failed to parse gpui-kit rev from Cargo.lock");
}

fn extract_cargo_lock_gpui_packages(cargo_lock: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    let mut in_gpui = false;
    let mut version = String::new();
    let mut checksum = String::new();

    for line in cargo_lock.lines() {
        if line == "[[package]]" {
            if in_gpui {
                entries.push((std::mem::take(&mut version), std::mem::take(&mut checksum)));
            }
            in_gpui = false;
            version.clear();
            checksum.clear();
        } else if line == r#"name = "gpui""# {
            in_gpui = true;
        } else if in_gpui {
            if let Some(rest) = line
                .strip_prefix("version = \"")
                .and_then(|s| s.strip_suffix('"'))
            {
                version = rest.to_owned();
            } else if let Some(rest) = line
                .strip_prefix("checksum = \"")
                .and_then(|s| s.strip_suffix('"'))
            {
                checksum = rest.to_owned();
            }
        }
    }
    if in_gpui {
        entries.push((version, checksum));
    }
    entries
}

fn resolve_bash_program() -> Option<PathBuf> {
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
                return Some(path);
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
                    return Some(candidate);
                }
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        Some(PathBuf::from("bash"))
    }
}

#[test]
fn vendor_setup_script_matches_cargo_pins_and_gitignore() {
    let root = workspace_root();
    let gitignore = read_normalized(&root.join(".gitignore"));
    let cargo_toml = read_normalized(&root.join("Cargo.toml"));
    let cargo_lock = read_normalized(&root.join("Cargo.lock"));
    let setup_script = read_normalized(&root.join("scripts/setup-vendor.sh"));

    let gitattributes = read_normalized(&root.join(".gitattributes"));
    assert!(
        gitattributes
            .lines()
            .any(|line| line.trim() == "*.sh text eol=lf"),
        ".gitattributes must enforce LF line endings for *.sh scripts"
    );

    assert!(
        gitignore
            .lines()
            .any(|line| matches!(line.trim(), "/vendor" | "/vendor/" | "vendor" | "vendor/")),
        ".gitignore must ignore vendor/"
    );

    let script_kit_rev = extract_shell_var(&setup_script, "EXPECTED_GPUI_KIT_REV");
    let script_gpui_ver = extract_shell_var(&setup_script, "EXPECTED_GPUI_VERSION");
    let script_gpui_chk = extract_shell_var(&setup_script, "EXPECTED_GPUI_CHECKSUM");

    let toml_kit_rev = extract_cargo_toml_gpui_kit_rev(&cargo_toml);
    let lock_kit_rev = extract_cargo_lock_gpui_kit_rev(&cargo_lock);
    assert_eq!(
        script_kit_rev, toml_kit_rev,
        "scripts/setup-vendor.sh gpui-kit rev must match Cargo.toml"
    );
    assert_eq!(
        script_kit_rev, lock_kit_rev,
        "scripts/setup-vendor.sh gpui-kit rev must match Cargo.lock"
    );

    let gpui_entries = extract_cargo_lock_gpui_packages(&cargo_lock);
    assert_eq!(
        gpui_entries.len(),
        1,
        "Cargo.lock must resolve exactly one gpui package"
    );
    assert_eq!(
        script_gpui_ver, gpui_entries[0].0,
        "scripts/setup-vendor.sh gpui version must match Cargo.lock"
    );
    assert_eq!(
        script_gpui_chk, gpui_entries[0].1,
        "scripts/setup-vendor.sh gpui checksum must match Cargo.lock"
    );

    if let Some(bash) = resolve_bash_program() {
        let output = Command::new(bash)
            .arg(root.join("scripts/setup-vendor.sh"))
            .arg("--check")
            .output()
            .expect("failed to execute scripts/setup-vendor.sh --check");
        assert!(
            output.status.success(),
            "scripts/setup-vendor.sh --check failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn agents_claude_and_contributing_docs_are_consistent() {
    let root = workspace_root();
    let agents_md = read_normalized(&root.join("AGENTS.md"));
    let claude_md = read_normalized(&root.join("CLAUDE.md"));
    let contributing_md = read_normalized(&root.join("CONTRIBUTING.md"));

    for (name, content) in [
        ("AGENTS.md", &agents_md),
        ("CLAUDE.md", &claude_md),
        ("CONTRIBUTING.md", &contributing_md),
    ] {
        for needle in ["scripts/setup-vendor.sh", "vendor/gpui-kit", "vendor/gpui"] {
            assert!(content.contains(needle), "{name} must reference `{needle}`");
        }
    }

    for needle in [
        "@AGENTS.md",
        "crates/shale-core",
        "crates/shale-ui",
        "AppCommand",
        "CoreEvent",
        "Never block the GPUI UI thread",
        "cargo fmt --all -- --check",
        "cargo clippy --workspace --all-targets --locked -- -D warnings",
        "cargo test --workspace --locked",
        "SecretKey",
        ".gitignore",
    ] {
        assert!(
            claude_md.contains(needle),
            "CLAUDE.md missing required guidance: `{needle}`"
        );
    }
}
