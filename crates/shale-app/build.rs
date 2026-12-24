//! Embeds the Shale icon and version information into the Windows executable.

// A build script reports a failure by panicking.
#![allow(clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::{env, fs};

use embed_resource::CompilationResult;

#[path = "build_support/windows_resource.rs"]
mod windows_resource;

/// Also used by the MSI (`packaging/windows/shale.wxs`). Regenerate it with
/// `packaging/scripts/generate_icons.py --ico`.
const ICON_PATH: &str = "../../packaging/windows/shale.ico";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build_support/windows_resource.rs");
    println!("cargo:rerun-if-changed={ICON_PATH}");

    // `cfg!(windows)` would describe the build host, not the target.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_windows_resources();
    }
}

fn embed_windows_resources() {
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let version = env::var("CARGO_PKG_VERSION").expect("cargo sets CARGO_PKG_VERSION");

    // The script and icon sit side by side so that every resource compiler
    // finds `shale.ico` without an escaped absolute path in the script.
    fs::copy(
        Path::new(ICON_PATH),
        out_dir.join(windows_resource::ICON_FILE_NAME),
    )
    .expect("copy packaging/windows/shale.ico to OUT_DIR");
    let script_path = out_dir.join("shale-resources.rc");
    fs::write(&script_path, windows_resource::resource_script(&version))
        .expect("write the Windows resource script to OUT_DIR");

    match embed_resource::compile(&script_path, embed_resource::NONE) {
        CompilationResult::Ok | CompilationResult::NotWindows => {}
        // Keeps cross-target `cargo check` usable without a resource compiler.
        // The release workflow rejects an executable that lacks the resources.
        CompilationResult::NotAttempted(reason) => {
            println!("cargo:warning=shale.exe will have no icon or version information: {reason}")
        }
        CompilationResult::Failed(reason) => {
            panic!("failed to compile the Windows resources: {reason}")
        }
    }
}
