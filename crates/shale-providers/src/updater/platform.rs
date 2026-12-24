//! Picks the release file for this system.

use super::version::SemVer;
use super::{GitHubReleaseAsset, UpdateError};

/// Platform target triple for Apple Silicon macOS release assets.
pub const TARGET_MACOS_ARM64: &str = "aarch64-apple-darwin";
/// Platform target triple for Intel macOS release assets.
pub const TARGET_MACOS_X86_64: &str = "x86_64-apple-darwin";
/// Platform target triple for Linux x86_64 release assets.
pub const TARGET_LINUX_X86_64: &str = "x86_64-unknown-linux-gnu";
/// Platform target triple for Linux ARM64 release assets.
pub const TARGET_LINUX_ARM64: &str = "aarch64-unknown-linux-gnu";
/// Platform target triple for Windows x86_64 release assets.
pub const TARGET_WINDOWS_X86_64: &str = "x86_64-pc-windows-msvc";
/// Platform target triple for Windows ARM64 release assets.
pub const TARGET_WINDOWS_ARM64: &str = "aarch64-pc-windows-msvc";
/// Fallback target label returned when the host OS/architecture has no known release triple.
pub const TARGET_UNKNOWN: &str = "unknown";

/// Linux package that installed the running binary.
///
/// Such an installation must be updated with the same kind of package, so the
/// checker offers it that file instead of the default AppImage or tarball.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxPackageFormat {
    /// Debian package (`.deb`).
    Deb,
    /// RPM package (`.rpm`).
    Rpm,
    /// Flatpak bundle (`.flatpak`).
    Flatpak,
}

impl LinuxPackageFormat {
    const ALL: [Self; 3] = [Self::Deb, Self::Rpm, Self::Flatpak];

    /// Parses the `share/shale/package-format` marker that
    /// `packaging/linux/build-packages.sh` writes into every package.
    #[must_use]
    pub fn from_marker(marker: &str) -> Option<Self> {
        let marker = marker.trim();
        Self::ALL
            .into_iter()
            .find(|format| &format.file_suffix()[1..] == marker)
    }

    const fn file_suffix(self) -> &'static str {
        match self {
            Self::Deb => ".deb",
            Self::Rpm => ".rpm",
            Self::Flatpak => ".flatpak",
        }
    }
}

/// Maps a Rust `target_os` and `target_arch` pair (as exposed by
/// [`std::env::consts::OS`] and [`std::env::consts::ARCH`]) to the canonical
/// Shale release target triple, or [`TARGET_UNKNOWN`] if unsupported.
#[must_use]
pub fn platform_target_for(os: &str, arch: &str) -> &'static str {
    match (os, arch) {
        ("macos", "aarch64") => TARGET_MACOS_ARM64,
        ("macos", "x86_64") => TARGET_MACOS_X86_64,
        ("linux", "x86_64") => TARGET_LINUX_X86_64,
        ("linux", "aarch64") => TARGET_LINUX_ARM64,
        ("windows", "x86_64") => TARGET_WINDOWS_X86_64,
        ("windows", "aarch64") => TARGET_WINDOWS_ARM64,
        _ => TARGET_UNKNOWN,
    }
}

/// Returns the canonical Shale release target triple for the host platform,
/// or [`TARGET_UNKNOWN`] when the host OS/architecture has no known release target.
#[must_use]
pub const fn current_platform_target() -> &'static str {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        TARGET_MACOS_ARM64
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        TARGET_MACOS_X86_64
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        TARGET_LINUX_X86_64
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        TARGET_LINUX_ARM64
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        TARGET_WINDOWS_X86_64
    } else if cfg!(all(target_os = "windows", target_arch = "aarch64")) {
        TARGET_WINDOWS_ARM64
    } else {
        TARGET_UNKNOWN
    }
}

fn is_sidecar_asset(name_lower: &str) -> bool {
    name_lower.contains("sha256sums")
        || name_lower.ends_with(".sha256")
        || name_lower.ends_with(".sha256.txt")
        || name_lower.ends_with(".sig")
        || name_lower.ends_with(".minisig")
        || name_lower.ends_with(".asc")
        || name_lower.ends_with(".zsync")
}

/// Packages are only offered to installations that came from the same format.
fn is_linux_package(name_lower: &str) -> bool {
    LinuxPackageFormat::ALL
        .iter()
        .any(|format| name_lower.ends_with(format.file_suffix()))
}

fn linux_appimage_arch(target_lower: &str) -> Option<&'static str> {
    if target_lower == TARGET_LINUX_X86_64 {
        Some("x86_64")
    } else if target_lower == TARGET_LINUX_ARM64 {
        Some("aarch64")
    } else {
        None
    }
}

fn matches_linux_appimage(name_lower: &str, target_lower: &str, arch: &str) -> bool {
    if !name_lower.ends_with(".appimage") {
        return false;
    }
    name_lower.contains(target_lower)
        || name_lower.contains(&format!("-{arch}.appimage"))
        || name_lower.contains(&format!("_{arch}.appimage"))
}

pub(super) fn select_platform_asset<'a>(
    assets: &'a [GitHubReleaseAsset],
    target: &str,
    package_format: Option<LinuxPackageFormat>,
) -> Option<&'a GitHubReleaseAsset> {
    let target_lower = target.trim().to_ascii_lowercase();
    if target_lower.is_empty() || target_lower == TARGET_UNKNOWN {
        return None;
    }
    if let Some(format) = package_format {
        // No fallback to another format: an AppImage or tarball next to an
        // installed package would leave two copies of Shale on the system.
        return assets.iter().find(|asset| {
            let name_lower = asset.name.to_ascii_lowercase();
            name_lower.contains(&target_lower) && name_lower.ends_with(format.file_suffix())
        });
    }
    if let Some(arch) = linux_appimage_arch(&target_lower)
        && let Some(appimage) = assets.iter().find(|asset| {
            let name_lower = asset.name.to_ascii_lowercase();
            !is_sidecar_asset(&name_lower)
                && matches_linux_appimage(&name_lower, &target_lower, arch)
        })
    {
        return Some(appimage);
    }
    assets.iter().find(|asset| {
        let name_lower = asset.name.to_ascii_lowercase();
        !is_sidecar_asset(&name_lower)
            && !is_linux_package(&name_lower)
            && name_lower.contains(&target_lower)
    })
}

/// Names the newer release in the error, so that a failed signature check does
/// not hide from the user that an update exists.
pub(super) fn unverified_release(version: &SemVer, cause: &UpdateError) -> UpdateError {
    UpdateError::UnverifiedRelease {
        version: version.clone(),
        reason: cause.to_string(),
    }
}

pub(super) fn find_checksums_asset(assets: &[GitHubReleaseAsset]) -> Option<&GitHubReleaseAsset> {
    assets.iter().find(|asset| {
        let lower = asset.name.to_ascii_lowercase();
        lower == "sha256sums.txt" || lower == "sha256sums"
    })
}
