//! Guards for the crate boundaries promised in `AGENTS.md` (issue #425).
//!
//! Clippy stops `shale-core` and `shale-ui` from calling I/O of the standard library (see the
//! `clippy.toml` of each). These tests cover what Clippy cannot see: which crates each manifest
//! pulls in, and whether the lints are still switched on.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

/// Everything `shale-core` may link. All are pure: no UI, HTTP, SQLite, or disk.
const SHALE_CORE_ALLOWED: &[&str] = &[
    "chardetng",
    "chrono",
    "encoding_rs",
    "icu_normalizer",
    "serde",
    "serde_json",
    "thiserror",
    "unicode-segmentation",
    "url",
    "uuid",
];

/// Everything `shale-ui` may link. No HTTP, SQLite, or disk: side effects cross via `shale-core`.
const SHALE_UI_ALLOWED: &[&str] = &[
    "chrono",
    // Formats the messages of the interface. It gets their text and reads no files.
    "fluent-bundle",
    "gpui-kit",
    "image",
    "markdown",
    // Pure-Rust XML parser for sanitizing SVG previews before GPUI rasterizes them.
    "roxmltree",
    "serde",
    "serde_json",
    "shale-core",
    "tracing",
    "url",
    "uuid",
];

/// Every workspace crate and the workspace crates that it may link.
const WORKSPACE_LAYERS: &[(&str, &[&str])] = &[
    ("shale-core", &[]),
    ("shale-net", &[]),
    ("shale-store", &["shale-core"]),
    ("shale-providers", &["shale-core", "shale-net"]),
    ("shale-mcp", &["shale-core", "shale-net"]),
    ("shale-ui", &["shale-core"]),
    (
        "shale-app",
        &[
            "shale-core",
            "shale-mcp",
            "shale-net",
            "shale-providers",
            "shale-store",
            "shale-ui",
        ],
    ),
    (
        "shale-bench",
        &[
            "shale-app",
            "shale-core",
            "shale-providers",
            "shale-store",
            "shale-ui",
        ],
    ),
];

/// The only crates that may return `anyhow` errors outside tests. Libraries use `thiserror`.
const ANYHOW_ALLOWED: &[&str] = &["shale-app", "shale-bench"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Normal,
    Build,
    Dev,
}

struct Dependency {
    /// Package name in the registry, even when the manifest renames it.
    package: String,
    /// Identifier used in Rust source.
    ident: String,
    kind: Kind,
}

struct Package {
    name: String,
    dir: PathBuf,
    /// Root source file of every lib and bin target.
    target_roots: Vec<PathBuf>,
    dependencies: Vec<Dependency>,
}

impl Package {
    /// Names of the packages that the crate links outside tests, on any operating system.
    fn linked(&self) -> BTreeSet<&str> {
        self.dependencies
            .iter()
            .filter(|dependency| dependency.kind == Kind::Normal)
            .map(|dependency| dependency.package.as_str())
            .collect()
    }
}

fn text(value: &Value) -> String {
    value.as_str().expect("metadata string").to_owned()
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn workspace_packages() -> Vec<Package> {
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
        .current_dir(workspace_root())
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
                        kind: match dependency["kind"].as_str() {
                            None => Kind::Normal,
                            Some("build") => Kind::Build,
                            Some("dev") => Kind::Dev,
                            Some(other) => panic!("unknown dependency kind {other}"),
                        },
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
    for (crate_name, list_name, allowed) in [
        ("shale-core", "SHALE_CORE_ALLOWED", SHALE_CORE_ALLOWED),
        ("shale-ui", "SHALE_UI_ALLOWED", SHALE_UI_ALLOWED),
    ] {
        let package = packages
            .iter()
            .find(|package| package.name == crate_name)
            .unwrap_or_else(|| panic!("{crate_name} is not in the workspace"));
        // Dev-dependencies never reach the shipped crate, so they stay free.
        let actual = package.linked();
        let allowed: BTreeSet<&str> = allowed.iter().copied().collect();
        let added: Vec<_> = actual.difference(&allowed).collect();
        assert!(
            added.is_empty(),
            "{crate_name} must stay free of network, SQLite, and disk access (and shale-core of \
             UI), but now depends on {added:?}. If a new dependency does any of that, move the \
             code to another crate and pass the result in through `AppCommand` and `CoreEvent`. \
             If it is pure, add it to `{list_name}` in {}.",
            file!()
        );
        let removed: Vec<_> = allowed.difference(&actual).collect();
        assert!(
            removed.is_empty(),
            "{crate_name} no longer depends on {removed:?}. Remove it from `{list_name}` in {}.",
            file!()
        );
    }
}

#[test]
fn workspace_crates_link_only_the_layers_below_them() {
    let packages = workspace_packages();
    let members: BTreeSet<&str> = packages.iter().map(|p| p.name.as_str()).collect();
    let listed: BTreeSet<&str> = WORKSPACE_LAYERS.iter().map(|(name, _)| *name).collect();
    assert_eq!(
        members,
        listed,
        "the workspace members (left) and `WORKSPACE_LAYERS` in {} (right) differ. List each \
         crate there with the workspace crates that it may link, and describe a new one in \
         AGENTS.md, CLAUDE.md, CONTRIBUTING.md, README.md, and docs/ARCHITECTURE.md.",
        file!()
    );
    for (name, allowed) in WORKSPACE_LAYERS {
        let package = packages.iter().find(|p| p.name == *name).unwrap();
        for dependency in package.linked().intersection(&members) {
            assert!(
                allowed.contains(dependency),
                "{name} must not depend on {dependency} (see the crate boundaries in AGENTS.md). \
                 Move the shared code to a crate that both may use. If the boundary itself \
                 changes, update AGENTS.md and `WORKSPACE_LAYERS` in {}.",
                file!()
            );
        }
    }
}

#[test]
fn gpui_is_reached_only_through_gpui_kit() {
    for package in workspace_packages() {
        for dependency in &package.dependencies {
            let name = dependency.package.as_str();
            // The helper crates of gpui use both spellings, such as `gpui_platform`.
            let is_gpui = name == "gpui" || name.starts_with("gpui-") || name.starts_with("gpui_");
            assert!(
                name == "gpui-kit" || !is_gpui,
                "{} depends on `{name}`. Use `gpui-kit.workspace = true` and its re-exports \
                 instead, so that only one gpui version is linked.",
                package.name
            );
        }
    }
}

#[test]
fn libraries_return_typed_errors() {
    for package in workspace_packages() {
        assert!(
            ANYHOW_ALLOWED.contains(&package.name.as_str()) || !package.linked().contains("anyhow"),
            "{} is a library and depends on `anyhow`. Define an error type with `thiserror`, or \
             move `anyhow` to [dev-dependencies] if only tests use it.",
            package.name
        );
    }
}

/// Cargo's `unused_dependencies` lint (see the root manifest) cannot report a dependency that
/// another dependency also links, or one for another operating system. This searches the sources.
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
        let mut build = String::new();
        for path in ["build.rs", "build_support"] {
            let path = package.dir.join(path);
            if path.exists() {
                collect_rust_sources(&path, &mut build);
            }
        }
        let mut with_tests = shipped.clone();
        for folder in ["tests", "examples"] {
            let folder = package.dir.join(folder);
            if folder.exists() {
                collect_rust_sources(&folder, &mut with_tests);
            }
        }
        for dependency in &package.dependencies {
            let sources = match dependency.kind {
                Kind::Normal => &shipped,
                Kind::Build => &build,
                Kind::Dev => &with_tests,
            };
            if !names_crate(sources, &dependency.ident) {
                unused.push(format!("{}: {}", package.name, dependency.package));
            }
        }
    }
    assert!(
        unused.is_empty(),
        "these dependencies are not used: {unused:?}. Remove them from the manifest, or move \
         them to [dev-dependencies] if only tests use them."
    );
}

#[test]
fn boundary_lints_stay_enabled() {
    let crates = workspace_root().join("crates");
    let forbid_unsafe = "#![forbid(unsafe_code)]";
    let deny_io = "#![deny(clippy::disallowed_methods, clippy::disallowed_types)]";
    for (crate_name, attribute) in [
        ("shale-core", deny_io),
        ("shale-ui", deny_io),
        ("shale-ui", forbid_unsafe),
        ("shale-providers", forbid_unsafe),
        ("shale-net", forbid_unsafe),
        // The store makes two system calls, so it can only deny.
        ("shale-store", "#![deny(unsafe_code)]"),
    ] {
        let lib = fs::read_to_string(crates.join(crate_name).join("src/lib.rs")).expect("lib.rs");
        assert!(
            lib.lines().any(|line| line == attribute),
            "{crate_name}/src/lib.rs must keep `{attribute}`"
        );
    }
    for package in workspace_packages() {
        let manifest = fs::read_to_string(package.dir.join("Cargo.toml")).expect("manifest");
        let mut lines = manifest.lines().skip_while(|line| *line != "[lints]");
        assert_eq!(
            lines.nth(1),
            Some("workspace = true"),
            "add `[lints]` with `workspace = true` to the manifest of {}, or the lints of the \
             root manifest do not apply to it",
            package.name
        );
    }
}

/// Clippy reads only the closest `clippy.toml`, so the files of the pure crates repeat the others.
#[test]
fn clippy_settings_of_the_pure_crates_agree() {
    let root = workspace_root();
    let settings = |path: &str| -> BTreeSet<String> {
        fs::read_to_string(root.join(path))
            .expect("clippy.toml")
            .lines()
            .map(|line| line.trim().to_owned())
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect()
    };
    let workspace = settings("clippy.toml");
    let core = settings("crates/shale-core/clippy.toml");
    let ui = settings("crates/shale-ui/clippy.toml");
    // Everything holds for shale-ui. shale-core cannot reach GPUI, so rules for it are left out.
    let expected: BTreeSet<String> = workspace.union(&core).cloned().collect();
    let missing: Vec<_> = expected.difference(&ui).collect();
    let extra: Vec<_> = ui.difference(&expected).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "crates/shale-ui/clippy.toml must hold the lines of clippy.toml and of \
         crates/shale-core/clippy.toml. Missing: {missing:#?}, only there: {extra:#?}"
    );
    let missing: Vec<_> = workspace
        .difference(&core)
        .filter(|line| !line.contains("gpui_component::"))
        .collect();
    assert!(
        missing.is_empty(),
        "crates/shale-core/clippy.toml must repeat these lines of clippy.toml: {missing:#?}"
    );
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
