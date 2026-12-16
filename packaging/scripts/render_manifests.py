#!/usr/bin/env python3
"""Render release-ready Homebrew Cask and WinGet manifests from SHA256SUMS.txt.

Reads the Homebrew template in ``packaging/homebrew/shale.rb`` and the
multi-file WinGet templates in ``packaging/windows/winget/`` (version,
defaultLocale, and installer manifests), substitutes the release version,
derived 4-part Windows Installer (MSI) version, tag URLs, and verified SHA-256
digests from ``SHA256SUMS.txt``, and writes the rendered manifests to
``--output-dir`` so they can be attached to the GitHub Release or submitted
directly to homebrew-cask / winget-pkgs.

Also exposes ``--print-msi-version <semver>`` so the Windows release workflow
and WinGet installer manifest share one canonical SemVer -> MSI version mapping.
"""

from __future__ import annotations

import argparse
import hashlib
from pathlib import Path
import re
import sys


SHA256_RE = re.compile(r"^[0-9a-fA-F]{64}$")
SEMVER_RE = re.compile(
    r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:-([0-9A-Za-z.-]+))?$"
)
PRERELEASE_CHANNEL_RE = re.compile(
    r"^(dev|nightly|snapshot|alpha|a|beta|b|rc)(?:\.?([0-9]+))?$",
    re.IGNORECASE,
)

# MSI 4th-field (revision) bands in 0..=65535.
# Final releases always map to 65535 so every prerelease of MAJOR.MINOR.PATCH
# orders strictly below the final release in 4-part numeric version comparisons
# while remaining distinct from it.
MSI_FINAL_REVISION = 65535
_CHANNEL_BANDS: dict[str, tuple[int, int]] = {
    "dev": (0, 999),
    "nightly": (1000, 1999),
    "snapshot": (1000, 1999),
    "alpha": (10000, 19999),
    "a": (10000, 19999),
    "beta": (20000, 29999),
    "b": (20000, 29999),
    "rc": (30000, 39999),
}
_CUSTOM_PRERELEASE_START = 40000
_CUSTOM_PRERELEASE_SPAN = MSI_FINAL_REVISION - _CUSTOM_PRERELEASE_START

WINGET_VERSION_FILENAME = "Shale.Shale.yaml"
WINGET_LOCALE_FILENAME = "Shale.Shale.locale.en-US.yaml"
WINGET_INSTALLER_FILENAME = "Shale.Shale.installer.yaml"


def semver_to_msi_version(version: str) -> str:
    """Map a semantic version to a distinct 4-part Windows Installer version.

    Windows Installer ProductVersion supports MAJOR.MINOR.PATCH.REVISION with
    MAJOR/MINOR in 0..=255 and PATCH/REVISION in 0..=65535. Final releases use
    REVISION=65535 and prereleases use 0..=65534 so RC and final builds never
    share a ProductVersion/DisplayVersion.
    """
    match = SEMVER_RE.match(version)
    if not match:
        raise ValueError(f"invalid semantic version: {version!r}")

    major = int(match.group(1))
    minor = int(match.group(2))
    patch = int(match.group(3))
    prerelease = match.group(4)

    if major > 255 or minor > 255 or patch > 65535:
        raise ValueError(
            f"version {version!r} exceeds Windows Installer bounds "
            "(major<=255, minor<=255, patch<=65535)"
        )

    if prerelease is None:
        revision = MSI_FINAL_REVISION
    else:
        identifiers = prerelease.split(".")
        if any(not ident for ident in identifiers):
            raise ValueError(f"invalid prerelease identifier in version: {version!r}")

        channel_match = PRERELEASE_CHANNEL_RE.match(prerelease)
        if channel_match:
            channel = channel_match.group(1).lower()
            base, max_rev = _CHANNEL_BANDS[channel]
            ordinal_str = channel_match.group(2)
            if ordinal_str is None:
                revision = base
            else:
                ordinal = int(ordinal_str)
                revision = base + 1 + ordinal
                if revision > max_rev:
                    raise ValueError(
                        f"prerelease ordinal {ordinal} in {version!r} exceeds MSI revision band {base}..{max_rev}"
                    )
        else:
            digest = hashlib.sha256(prerelease.lower().encode("utf-8")).digest()
            offset = int.from_bytes(digest[:4], "big") % _CUSTOM_PRERELEASE_SPAN
            revision = _CUSTOM_PRERELEASE_START + offset

    return f"{major}.{minor}.{patch}.{revision}"


def parse_sha256sums(path: Path) -> dict[str, str]:
    digests: dict[str, str] = {}
    for raw_line in path.read_text(encoding="utf-8-sig").splitlines():
        line = raw_line.strip()
        if not line:
            continue
        parts = line.split(None, 1)
        if len(parts) != 2:
            raise ValueError(f"malformed SHA256SUMS line: {raw_line!r}")
        digest, filename = parts[0].lower(), parts[1].lstrip("*").strip()
        if not SHA256_RE.match(digest):
            raise ValueError(f"invalid SHA-256 digest for {filename!r}: {digest!r}")
        digests[Path(filename).name] = digest
    return digests


def require_digest(digests: dict[str, str], filename: str) -> str:
    if filename not in digests:
        available = ", ".join(sorted(digests)) or "(none)"
        raise KeyError(
            f"expected release asset {filename!r} missing from SHA256SUMS.txt; available: {available}"
        )
    return digests[filename]


def _sub_exactly_once(pattern: str, repl: str, text: str, label: str, flags: int = 0) -> str:
    rendered, count = re.subn(pattern, repl, text, count=1, flags=flags)
    if count != 1:
        raise ValueError(f"expected exactly one {label} match in manifest template")
    return rendered


def render_homebrew(template: str, version: str, digests: dict[str, str]) -> str:
    arm_sha = require_digest(digests, f"shale-{version}-aarch64-apple-darwin.dmg")
    intel_sha = require_digest(digests, f"shale-{version}-x86_64-apple-darwin.dmg")

    rendered = _sub_exactly_once(
        r'^(\s*version\s+)"[^"]+"',
        rf'\1"{version}"',
        template,
        "Homebrew version",
        flags=re.MULTILINE,
    )
    rendered = rendered.replace("REPLACE_WITH_AARCH64_APPLE_DARWIN_DMG_SHA256", arm_sha)
    rendered = rendered.replace("REPLACE_WITH_X86_64_APPLE_DARWIN_DMG_SHA256", intel_sha)

    if "REPLACE_WITH_" in rendered:
        raise ValueError("unsubstituted placeholder remained in rendered shale.rb")
    return rendered


def render_winget_manifests(
    template_dir: Path, version: str, digests: dict[str, str]
) -> dict[str, str]:
    msi_version = semver_to_msi_version(version)
    zip_name = f"shale-{version}-x86_64-pc-windows-msvc.zip"
    msi_name = f"shale-{version}-x86_64.msi"
    zip_sha = require_digest(digests, zip_name).upper()
    msi_sha = require_digest(digests, msi_name).upper()

    version_template = (template_dir / WINGET_VERSION_FILENAME).read_text(encoding="utf-8")
    locale_template = (template_dir / WINGET_LOCALE_FILENAME).read_text(encoding="utf-8")
    installer_template = (template_dir / WINGET_INSTALLER_FILENAME).read_text(encoding="utf-8")

    version_rendered = _sub_exactly_once(
        r"^(PackageVersion:\s*).*$",
        rf"\g<1>{version}",
        version_template,
        f"{WINGET_VERSION_FILENAME} PackageVersion",
        flags=re.MULTILINE,
    )

    locale_rendered = _sub_exactly_once(
        r"^(PackageVersion:\s*).*$",
        rf"\g<1>{version}",
        locale_template,
        f"{WINGET_LOCALE_FILENAME} PackageVersion",
        flags=re.MULTILINE,
    )
    locale_rendered = _sub_exactly_once(
        r"^(ReleaseNotesUrl:\s*https://github\.com/nkmohit/shale/releases/tag/v)[^\s]+$",
        rf"\g<1>{version}",
        locale_rendered,
        f"{WINGET_LOCALE_FILENAME} ReleaseNotesUrl",
        flags=re.MULTILINE,
    )

    installer_rendered = _sub_exactly_once(
        r"^(PackageVersion:\s*).*$",
        rf"\g<1>{version}",
        installer_template,
        f"{WINGET_INSTALLER_FILENAME} PackageVersion",
        flags=re.MULTILINE,
    )
    installer_rendered = _sub_exactly_once(
        r"(InstallerUrl:\s*https://github\.com/nkmohit/shale/releases/download/)v[^/]+/shale-[^\s]+-x86_64-pc-windows-msvc\.zip",
        rf"\g<1>v{version}/{zip_name}",
        installer_rendered,
        f"{WINGET_INSTALLER_FILENAME} zip InstallerUrl",
    )
    installer_rendered = _sub_exactly_once(
        r"(InstallerUrl:\s*https://github\.com/nkmohit/shale/releases/download/)v[^/]+/shale-[^\s]+-x86_64\.msi",
        rf"\g<1>v{version}/{msi_name}",
        installer_rendered,
        f"{WINGET_INSTALLER_FILENAME} msi InstallerUrl",
    )
    installer_rendered = _sub_exactly_once(
        r"^(\s*DisplayVersion:\s*).*$",
        rf"\g<1>{msi_version}",
        installer_rendered,
        f"{WINGET_INSTALLER_FILENAME} DisplayVersion",
        flags=re.MULTILINE,
    )
    installer_rendered = installer_rendered.replace(
        "REPLACE_WITH_X86_64_WINDOWS_ZIP_SHA256", zip_sha
    )
    installer_rendered = installer_rendered.replace(
        "REPLACE_WITH_X86_64_WINDOWS_MSI_SHA256", msi_sha
    )

    rendered_files = {
        WINGET_VERSION_FILENAME: version_rendered,
        WINGET_LOCALE_FILENAME: locale_rendered,
        WINGET_INSTALLER_FILENAME: installer_rendered,
    }
    for name, content in rendered_files.items():
        if "REPLACE_WITH_" in content:
            raise ValueError(f"unsubstituted placeholder remained in rendered {name}")
    return rendered_files


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Render Homebrew Cask and multi-file WinGet manifests from SHA256SUMS.txt."
    )
    parser.add_argument(
        "--print-msi-version",
        metavar="VERSION",
        help="Print the 4-part Windows Installer version for a semantic version and exit",
    )
    parser.add_argument("--version", help="Release version (without leading 'v')")
    parser.add_argument("--checksums", type=Path, help="Path to SHA256SUMS.txt")
    parser.add_argument(
        "--homebrew-template",
        type=Path,
        default=Path("packaging/homebrew/shale.rb"),
        help="Path to Homebrew cask template",
    )
    parser.add_argument(
        "--winget-template-dir",
        type=Path,
        default=Path("packaging/windows/winget"),
        help="Directory containing multi-file WinGet manifest templates",
    )
    parser.add_argument(
        "--output-dir",
        type=Path,
        help="Directory where rendered shale.rb and multi-file WinGet manifests are written",
    )
    args = parser.parse_args()

    if args.print_msi_version is not None:
        print(semver_to_msi_version(args.print_msi_version))
        return 0

    if not args.version or args.checksums is None or args.output_dir is None:
        parser.error("--version, --checksums, and --output-dir are required unless --print-msi-version is used")

    # Validate semver early before writing any output files.
    semver_to_msi_version(args.version)

    digests = parse_sha256sums(args.checksums)
    args.output_dir.mkdir(parents=True, exist_ok=True)

    homebrew_rendered = render_homebrew(
        args.homebrew_template.read_text(encoding="utf-8"),
        args.version,
        digests,
    )
    homebrew_out = args.output_dir / "shale.rb"
    homebrew_out.write_text(homebrew_rendered, encoding="utf-8")

    winget_files = render_winget_manifests(
        args.winget_template_dir,
        args.version,
        digests,
    )
    written_winget: list[str] = []
    for filename, content in winget_files.items():
        out_path = args.output_dir / filename
        out_path.write_text(content, encoding="utf-8")
        written_winget.append(str(out_path))

    print(f"Rendered {homebrew_out} and {', '.join(written_winget)} for v{args.version}")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (KeyError, ValueError, FileNotFoundError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        raise SystemExit(1)
