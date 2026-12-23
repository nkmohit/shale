//! Guards for the crate boundaries promised in `AGENTS.md` (issue #425).
//!
//! Clippy's `disallowed_methods`/`disallowed_types` (see `clippy.toml`) stop
//! `shale-core` and `shale-ui` from calling std I/O. These tests cover what
//! Clippy cannot see: which crates each manifest pulls in.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

/// Everything `shale-core` may link. All are pure: no UI, HTTP, SQLite, or disk.
const SHALE_CORE_ALLOWED: &[&str] = &["chrono", "serde", "serde_json", "thiserror", "uuid"];

/// Everything `shale-ui` may link. Side effects cross via `shale-core` events.
const SHALE_UI_ALLOWED: &[&str] = &["chrono", "gpui-kit", "serde_json", "shale-core", "uuid"];

struct Dependency {
    /// Package name in the registry, even when the manifest renames it.
    package: String,
    /// Identifier used in Rust source.
    ident: String,
    is_dev: bool,
}

struct Package {
    name: String,
    dir: PathBuf,
    /// Root source file of every lib and bin target.
    target_roots: Vec<PathBuf>,
    dependencies: Vec<Dependency>,
}

fn text(value: &Value) -> String {
    value.as_str().expect("metadata string").to_owned()
}

fn workspace_packages() -> Vec<Package> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    // `--no-deps` lists only workspace members and needs no network. It reports
    // the dependencies of every `[target.*]` table, not just the host's.
    let output = Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
        ])
        .current_dir(root)
        .output()
        .expect("run cargo metadata");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: Value = serde_json::from_slice(&output.stdout).expect("metadata JSON");
    metadata["packages"]
        .as_array()
        .expect("packages")
        .iter()
        .map(|package| Package {
            name: text(&package["name"]),
            dir: PathBuf::from(text(&package["manifest_path"]))
                .parent()
                .expect("manifest directory")
                .to_owned(),
            target_roots: package["targets"]
                .as_array()
                .expect("targets")
                .iter()
                .filter(|target| {
                    let kinds = target["kind"].as_array().expect("target kind");
                    kinds.iter().any(|kind| kind == "lib" || kind == "bin")
                })
                .map(|target| PathBuf::from(text(&target["src_path"])))
                .collect(),
            dependencies: package["dependencies"]
                .as_array()
                .expect("dependencies")
                .iter()
                .map(|dependency| {
                    let package = text(&dependency["name"]);
                    let ident = dependency["rename"].as_str().unwrap_or(&package);
                    Dependency {
                        ident: ident.replace('-', "_"),
                        is_dev: dependency["kind"] == "dev",
                        package,
                    }
                })
                .collect(),
        })
        .collect()
}

fn collect_rust_sources(path: &Path, out: &mut String) {
    if path.is_dir() {
        for entry in fs::read_dir(path).expect("read source directory") {
            collect_rust_sources(&entry.expect("directory entry").path(), out);
        }
    } else if path.extension().is_some_and(|ext| ext == "rs") {
        out.push_str(&fs::read_to_string(path).expect("read source file"));
        out.push('\n');
    }
}

/// Returns `true` if a non-comment line has a path or import that starts at `ident`.
fn names_crate(source: &str, ident: &str) -> bool {
    source
        .lines()
        .map(str::trim_start)
        .filter(|line| !line.starts_with("//"))
        .any(|line| {
            line.match_indices(ident).any(|(start, _)| {
                let before = &line[..start];
                let after = &line[start + ident.len()..];
                let starts_ident =
                    !before.ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == ':');
                let is_import = ["use ", "extern crate "]
                    .iter()
                    .any(|keyword| before.ends_with(keyword));
                starts_ident
                    && (after.starts_with("::") || (is_import && after.starts_with([';', ' '])))
            })
        })
}

#[test]
fn pure_crates_depend_only_on_allowlisted_packages() {
    let packages = workspace_packages();
    for (crate_name, allowed) in [
        ("shale-core", SHALE_CORE_ALLOWED),
        ("shale-ui", SHALE_UI_ALLOWED),
    ] {
        let package = packages
            .iter()
            .find(|package| package.name == crate_name)
            .unwrap_or_else(|| panic!("{crate_name} is not in the workspace"));
        // Dev-dependencies never reach the shipped crate, so they stay free.
        let actual: BTreeSet<&str> = package
            .dependencies
            .iter()
            .filter(|dependency| !dependency.is_dev)
            .map(|dependency| dependency.package.as_str())
            .collect();
        let allowed: BTreeSet<&str> = allowed.iter().copied().collect();
        assert_eq!(
            actual, allowed,
            "{crate_name}'s dependencies differ from the allowlist in this test. Anything that \
             does UI (core only), network, SQLite, or disk I/O belongs in another crate."
        );
    }
}

#[test]
fn no_workspace_crate_depends_on_gpui_directly() {
    for package in workspace_packages() {
        assert!(
            package.dependencies.iter().all(|d| d.package != "gpui"),
            "{} depends on `gpui`; use `gpui-kit` so that one gpui version is resolved",
            package.name
        );
    }
}

/// `cargo::unused_dependencies` (denied in the root manifest) cannot report a
/// dependency that another dependency also links, which hid `tracing` in
/// `shale-ui` and `uuid` in `shale-mcp`. This checks the sources instead.
#[test]
fn every_dependency_is_named_in_the_crate_sources() {
    let mut unused = Vec::new();
    for package in workspace_packages() {
        let mut shipped = String::new();
        collect_rust_sources(&package.dir.join("src"), &mut shipped);
        for root in &package.target_roots {
            // Bins may live outside `src/`, such as shale-mcp's reference server.
            collect_rust_sources(root, &mut shipped);
        }
        let mut with_tests = shipped.clone();
        collect_rust_sources(&package.dir.join("tests"), &mut with_tests);
        for dependency in &package.dependencies {
            let sources = if dependency.is_dev {
                &with_tests
            } else {
                &shipped
            };
            if !names_crate(sources, &dependency.ident) {
                unused.push(format!("{}: {}", package.name, dependency.package));
            }
        }
    }
    assert!(
        unused.is_empty(),
        "unused dependencies (or used only in tests, so they belong in [dev-dependencies]): \
         {unused:?}"
    );
}

#[test]
fn boundary_lints_stay_enabled_in_crate_roots() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let forbid_unsafe = "#![forbid(unsafe_code)]";
    let deny_io = "#![deny(clippy::disallowed_methods, clippy::disallowed_types)]";
    for (crate_name, attribute) in [
        ("shale-core", deny_io),
        ("shale-ui", deny_io),
        ("shale-ui", forbid_unsafe),
        ("shale-store", forbid_unsafe),
        ("shale-providers", forbid_unsafe),
    ] {
        let lib = fs::read_to_string(crates.join(crate_name).join("src/lib.rs")).expect("lib.rs");
        assert!(
            lib.lines().any(|line| line == attribute),
            "{crate_name}/src/lib.rs must keep `{attribute}`"
        );
    }
}

#[test]
fn crate_name_matcher_ignores_prose_and_longer_identifiers() {
    assert!(names_crate("    tracing::warn!(\"x\");", "tracing"));
    assert!(names_crate("use tracing as log;", "tracing"));
    assert!(names_crate("extern crate gpui_kit as gpui;", "gpui_kit"));
    assert!(!names_crate("tracing_subscriber::fmt()", "tracing"));
    assert!(!names_crate(
        "let s = \"structured tracing filters\";",
        "tracing"
    ));
    assert!(!names_crate("// tracing::warn!()", "tracing"));
}
