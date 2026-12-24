//! The Windows executable must be a GUI program with an icon and version
//! information (issues 437 and 487).

use super::*;
use crate::windows_resource::{ICON_FILE_NAME, resource_script};

const SUBSYSTEM_GUI: u16 = 2;
const SUBSYSTEM_CONSOLE: u16 = 3;
const RT_ICON: u32 = 3;
const RT_GROUP_ICON: u32 = 14;
const RT_VERSION: u32 = 16;
const RESOURCE_SECTION_RVA: u32 = 0x1000;

type Resource = (u32, u32, Vec<u8>);

fn align4(bytes: &mut Vec<u8>) {
    bytes.resize(bytes.len().next_multiple_of(4), 0);
}

fn push_u16(bytes: &mut Vec<u8>, value: u16) {
    bytes.extend(value.to_le_bytes());
}

fn push_u32(bytes: &mut Vec<u8>, value: u32) {
    bytes.extend(value.to_le_bytes());
}

fn utf16z(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

/// One node of the nested `VS_VERSIONINFO` format.
fn version_node(
    key: &str,
    value_type: u16,
    value_len: u16,
    value: &[u8],
    children: &[Vec<u8>],
) -> Vec<u8> {
    let mut node = vec![0, 0];
    push_u16(&mut node, value_len);
    push_u16(&mut node, value_type);
    node.extend(utf16z(key));
    align4(&mut node);
    node.extend(value);
    for child in children {
        align4(&mut node);
        node.extend(child);
    }
    let len = u16::try_from(node.len()).expect("version node fits u16");
    node[..2].copy_from_slice(&len.to_le_bytes());
    node
}

fn version_info(file_version: &str) -> Vec<u8> {
    let strings: Vec<Vec<u8>> = [
        ("FileDescription", "Shale"),
        ("FileVersion", file_version),
        ("ProductName", "Shale"),
        ("ProductVersion", file_version),
    ]
    .iter()
    .map(|(key, value)| {
        let chars = u16::try_from(value.encode_utf16().count() + 1).expect("short value");
        version_node(key, 1, chars, &utf16z(value), &[])
    })
    .collect();
    let table = version_node("040904B0", 1, 0, &[], &strings);
    let string_info = version_node("StringFileInfo", 1, 0, &[], &[table]);
    version_node("VS_VERSION_INFO", 0, 52, &[0; 52], &[string_info])
}

fn icon_group(icon_id: u16) -> Vec<u8> {
    let mut group = Vec::new();
    for value in [0, 1, 1] {
        push_u16(&mut group, value);
    }
    group.extend([16, 16, 0, 0]);
    push_u16(&mut group, 1);
    push_u16(&mut group, 32);
    push_u32(&mut group, 4);
    push_u16(&mut group, icon_id);
    group
}

fn shale_resources(file_version: &str) -> Vec<Resource> {
    vec![
        (RT_ICON, 1, b"icon".to_vec()),
        (RT_GROUP_ICON, 1, icon_group(1)),
        (RT_VERSION, 1, version_info(file_version)),
    ]
}

/// Serializes a resource section with one directory chain per resource.
fn resource_section(resources: &[Resource]) -> Vec<u8> {
    const SUBDIRECTORY: u32 = 0x8000_0000;
    // Each chain is two single-entry directories (24 bytes each), one
    // language directory (24 bytes) and one data entry (16 bytes).
    let count = u32::try_from(resources.len()).expect("few resources");
    let root_len = 16 + 8 * count;
    let mut data_offset = root_len + 64 * count;

    let directory = |bytes: &mut Vec<u8>, entries: u16| {
        bytes.extend([0; 12]);
        push_u16(bytes, 0);
        push_u16(bytes, entries);
    };

    let mut section = Vec::new();
    directory(
        &mut section,
        u16::try_from(resources.len()).expect("few resources"),
    );
    for (index, (resource_type, _, _)) in (0_u32..).zip(resources) {
        push_u32(&mut section, *resource_type);
        push_u32(&mut section, SUBDIRECTORY | (root_len + 64 * index));
    }
    let mut payload = Vec::new();
    for (index, (_, id, data)) in (0_u32..).zip(resources) {
        let chain = root_len + 64 * index;
        directory(&mut section, 1);
        push_u32(&mut section, *id);
        push_u32(&mut section, SUBDIRECTORY | (chain + 24));
        directory(&mut section, 1);
        push_u32(&mut section, 0x0409);
        push_u32(&mut section, chain + 48);
        let len = u32::try_from(data.len()).expect("small resource");
        push_u32(&mut section, RESOURCE_SECTION_RVA + data_offset);
        push_u32(&mut section, len);
        section.extend([0; 8]);
        payload.extend(data);
        align4(&mut payload);
        data_offset += len.next_multiple_of(4);
    }
    section.extend(payload);
    section
}

/// Builds the smallest PE32+ image that the guard can inspect.
fn pe_image(subsystem: u16, resources: &[Resource]) -> Vec<u8> {
    const PE_OFFSET: usize = 0x40;
    const OPTIONAL_HEADER: usize = PE_OFFSET + 24;
    const OPTIONAL_HEADER_LEN: usize = 112 + 16 * 8;
    const SECTION_HEADER: usize = OPTIONAL_HEADER + OPTIONAL_HEADER_LEN;
    const SECTION_DATA: usize = 0x200;

    let section = resource_section(resources);
    let section_len = u32::try_from(section.len()).expect("small section");
    let mut image = vec![0; SECTION_DATA];
    let mut put = |offset: usize, bytes: &[u8]| {
        image[offset..offset + bytes.len()].copy_from_slice(bytes);
    };
    put(0, b"MZ");
    put(0x3C, &0x40_u32.to_le_bytes());
    put(PE_OFFSET, b"PE\0\0");
    put(PE_OFFSET + 6, &1_u16.to_le_bytes());
    put(PE_OFFSET + 20, &240_u16.to_le_bytes());
    put(OPTIONAL_HEADER, &0x20B_u16.to_le_bytes());
    put(OPTIONAL_HEADER + 68, &subsystem.to_le_bytes());
    put(OPTIONAL_HEADER + 108, &16_u32.to_le_bytes());
    if !resources.is_empty() {
        put(
            OPTIONAL_HEADER + 112 + 16,
            &RESOURCE_SECTION_RVA.to_le_bytes(),
        );
        put(OPTIONAL_HEADER + 112 + 20, &section_len.to_le_bytes());
    }
    put(SECTION_HEADER, b".rsrc");
    put(SECTION_HEADER + 8, &section_len.to_le_bytes());
    put(SECTION_HEADER + 12, &RESOURCE_SECTION_RVA.to_le_bytes());
    put(SECTION_HEADER + 16, &section_len.to_le_bytes());
    put(SECTION_HEADER + 20, &0x200_u32.to_le_bytes());
    image.extend(section);
    image
}

fn verify(image: &[u8]) -> Output {
    let dir = tempfile::tempdir().expect("temp dir");
    let exe = dir.path().join("shale.exe");
    fs::write(&exe, image).expect("write PE fixture");
    run(
        &["verify-windows-exe", exe.to_str().expect("UTF-8 temp path")],
        &[],
    )
}

fn assert_rejected(image: &[u8], reason: &str) {
    let output = verify(image);
    assert_failed(&output);
    assert!(
        stderr(&output).contains(reason),
        "expected {reason:?} in stderr:\n{}",
        stderr(&output)
    );
}

#[test]
fn guard_accepts_a_gui_executable_with_icon_and_current_version() {
    let resources = shale_resources(&manifest_workspace_version());
    assert_ok(&verify(&pe_image(SUBSYSTEM_GUI, &resources)));
}

#[test]
fn guard_rejects_a_console_subsystem_executable() {
    let resources = shale_resources(&manifest_workspace_version());
    assert_rejected(
        &pe_image(SUBSYSTEM_CONSOLE, &resources),
        "PE subsystem is 3",
    );
}

#[test]
fn guard_rejects_missing_or_mismatched_resources() {
    let version = manifest_workspace_version();
    assert_rejected(&pe_image(SUBSYSTEM_GUI, &[]), "no RT_GROUP_ICON");

    let mut wrong_icon_id = shale_resources(&version);
    wrong_icon_id[1].1 = 2;
    assert_rejected(
        &pe_image(SUBSYSTEM_GUI, &wrong_icon_id),
        "no RT_GROUP_ICON resource with id 1",
    );

    let mut dangling_icon = shale_resources(&version);
    dangling_icon[1].2 = icon_group(9);
    assert_rejected(
        &pe_image(SUBSYSTEM_GUI, &dangling_icon),
        "missing RT_ICON 9",
    );

    let mut no_version = shale_resources(&version);
    no_version.pop();
    assert_rejected(&pe_image(SUBSYSTEM_GUI, &no_version), "no VERSIONINFO");

    assert_rejected(
        &pe_image(SUBSYSTEM_GUI, &shale_resources("")),
        "VERSIONINFO has no FileVersion",
    );
    assert_rejected(
        &pe_image(SUBSYSTEM_GUI, &shale_resources("9.9.9")),
        "FileVersion is '9.9.9'",
    );
    assert_rejected(b"not an executable", "not a PE file");
}

/// Checks the real executable that Cargo built for this test run.
#[cfg(windows)]
#[test]
fn built_executable_has_the_expected_subsystem_icon_and_version() {
    let subsystem = if cfg!(debug_assertions) {
        "console"
    } else {
        "windows"
    };
    assert_ok(&run(
        &["verify-windows-exe", env!("CARGO_BIN_EXE_shale"), subsystem],
        &[],
    ));
}

#[test]
fn release_builds_select_the_gui_subsystem() {
    let main = read_repo_normalized("crates/shale-app/src/main.rs");
    assert!(main.lines().any(|line| line
        == r#"#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]"#));
}

#[test]
fn release_workflow_verifies_the_executable_between_build_and_signing() {
    let windows = job_block(RELEASE_WORKFLOW, "build-windows");
    let position = |needle: &str| {
        windows
            .find(needle)
            .unwrap_or_else(|| panic!("build-windows is missing {needle:?}"))
    };
    let verify = position(
        "release_guards.sh verify-windows-exe target/x86_64-pc-windows-msvc/release/shale.exe",
    );
    assert!(position("name: Build release binary") < verify);
    assert!(verify < position("name: Sign shale.exe"));
    assert!(windows.contains(r#"-d IconPath="packaging/windows/shale.ico""#));
}

#[test]
fn resource_script_sets_the_window_icon_and_version() {
    let release = resource_script("1.2.3");
    // GPUI loads the window icon by resource id 1.
    assert!(release.starts_with(&format!("1 ICON \"{ICON_FILE_NAME}\"\n")));
    assert!(release.contains("\nFILEVERSION 1,2,3,0\nPRODUCTVERSION 1,2,3,0\n"));
    assert!(release.contains("\nFILEFLAGS 0x0L\n"));
    assert!(release.contains(r#"VALUE "ProductName", "Shale""#));
    assert!(release.contains(r#"VALUE "FileDescription", "Shale""#));
    assert!(release.contains(r#"VALUE "FileVersion", "1.2.3""#));

    let prerelease = resource_script("1.2.3-beta.4");
    assert!(prerelease.contains("\nFILEVERSION 1,2,3,0\n"));
    assert!(prerelease.contains("\nFILEFLAGS 0x2L\n"));
    assert!(prerelease.contains(r#"VALUE "FileVersion", "1.2.3-beta.4""#));
}

#[test]
fn committed_windows_icon_matches_the_generator() {
    let output = Command::new(resolve_python_program())
        .current_dir(repo_root())
        .args([
            "packaging/scripts/generate_icons.py",
            "--check-ico",
            "packaging/windows/shale.ico",
        ])
        .output()
        .expect("run generate_icons.py");
    assert_ok(&output);
}
