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

    let pin_ref = format!("dtolnay/rust-toolchain@{channel}");
    let msrv_ref = format!("dtolnay/rust-toolchain@{msrv_raw}");
    for (name, workflow) in [("ci.yml", &ci), ("release.yml", &release)] {
        assert!(
            !workflow.contains("dtolnay/rust-toolchain@stable"),
            "{name} still floats on the stable toolchain"
        );
        assert!(
            workflow.contains(&pin_ref),
            "{name} does not install the pinned toolchain {channel}"
        );
    }

    assert!(ci.contains("name: MSRV"), "ci.yml is missing the MSRV job");
    assert!(
        ci.contains(&msrv_ref),
        "MSRV job does not install rust-version {msrv_raw}"
    );
    assert!(
        ci.contains(&format!("RUSTUP_TOOLCHAIN: \"{msrv_raw}\"")),
        "MSRV job must set RUSTUP_TOOLCHAIN so rust-toolchain.toml cannot override it"
    );
    assert!(
        ci.contains("cargo check --workspace --locked"),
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

fn read(path: &Path) -> String {
    fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()))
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
