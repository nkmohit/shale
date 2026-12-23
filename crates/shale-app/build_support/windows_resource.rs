//! Resource script for `shale.exe`. It lives outside `build.rs` so that the
//! release guard tests can check it on every host.

/// Icon file name that the script expects next to itself.
pub const ICON_FILE_NAME: &str = "shale.ico";

/// Returns the `.rc` source for the given Cargo package version.
///
/// The icon must have resource id 1: GPUI loads the window icon with
/// `LoadImageW(module, MAKEINTRESOURCE(1), IMAGE_ICON, ..)`. Constants are
/// numeric so that the script needs no Windows SDK headers.
pub fn resource_script(package_version: &str) -> String {
    let numeric_core = package_version
        .split(['-', '+'])
        .next()
        .expect("split yields at least one item");
    let core: Vec<u16> = numeric_core
        .split('.')
        .map(|part| {
            part.parse()
                .expect("each version number must fit the 16-bit VERSIONINFO field")
        })
        .collect();
    let [major, minor, patch] = core[..] else {
        panic!("expected a MAJOR.MINOR.PATCH package version, got {package_version}");
    };
    // The numeric version has no room for a prerelease suffix, so mark such a
    // build with VS_FF_PRERELEASE. The string values keep the full version.
    let file_flags = if package_version.contains('-') {
        "0x2L"
    } else {
        "0x0L"
    };

    // FileDescription is the name that Task Manager displays.
    // FILEOS 0x40004 is VOS_NT_WINDOWS32, FILETYPE 0x1 is VFT_APP, and language
    // 0x0409 with code page 1200 is US English in Unicode.
    format!(
        r#"1 ICON "{ICON_FILE_NAME}"

1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEFLAGSMASK 0x3FL
FILEFLAGS {file_flags}
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "CompanyName", "Shale Contributors"
            VALUE "FileDescription", "Shale"
            VALUE "FileVersion", "{package_version}"
            VALUE "InternalName", "shale"
            VALUE "LegalCopyright", "Licensed under Apache-2.0"
            VALUE "OriginalFilename", "shale.exe"
            VALUE "ProductName", "Shale"
            VALUE "ProductVersion", "{package_version}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x0409, 1200
    END
END
"#
    )
}
