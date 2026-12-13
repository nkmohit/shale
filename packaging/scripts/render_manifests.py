#!/usr/bin/env python3
"""Render release-ready Homebrew Cask and WinGet manifests from SHA256SUMS.txt.

Reads the template manifests in ``packaging/homebrew/shale.rb`` and
``packaging/windows/winget.yaml``, substitutes the release version, tag URLs,
and verified SHA-256 digests from ``SHA256SUMS.txt``, and writes the rendered
manifests to ``--output-dir`` so they can be attached to the GitHub Release or
submitted directly to homebrew-cask / winget-pkgs.
"""

from __future__ import annotations

import argparse
from pathlib import Path
import re
import sys


SHA256_RE = re.compile(r"^[0-9a-fA-F]{64}$")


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


def render_homebrew(template: str, version: str, digests: dict[str, str]) -> str:
    arm_sha = require_digest(digests, f"shale-{version}-aarch64-apple-darwin.dmg")
    intel_sha = require_digest(digests, f"shale-{version}-x86_64-apple-darwin.dmg")

    rendered = re.sub(
        r'^(\s*version\s+)"[^"]+"',
        rf'\1"{version}"',
        template,
        count=1,
        flags=re.MULTILINE,
    )
    rendered = rendered.replace("REPLACE_WITH_AARCH64_APPLE_DARWIN_DMG_SHA256", arm_sha)
    rendered = rendered.replace("REPLACE_WITH_X86_64_APPLE_DARWIN_DMG_SHA256", intel_sha)

    if "REPLACE_WITH_" in rendered:
        raise ValueError("unsubstituted placeholder remained in rendered shale.rb")
    return rendered


def render_winget(template: str, version: str, digests: dict[str, str]) -> str:
    zip_name = f"shale-{version}-x86_64-pc-windows-msvc.zip"
    msi_name = f"shale-{version}-x86_64.msi"
    zip_sha = require_digest(digests, zip_name).upper()
    msi_sha = require_digest(digests, msi_name).upper()

    rendered = re.sub(
        r"^(PackageVersion:\s*).*$",
        rf"\g<1>{version}",
        template,
        count=1,
        flags=re.MULTILINE,
    )
    rendered = re.sub(
        r"^(ReleaseNotesUrl:\s*https://github\.com/nkmohit/shale/releases/tag/v)[^\s]+$",
        rf"\g<1>{version}",
        rendered,
        count=1,
        flags=re.MULTILINE,
    )
    rendered = re.sub(
        r"(InstallerUrl:\s*https://github\.com/nkmohit/shale/releases/download/)v[^/]+/shale-[^\s]+-x86_64-pc-windows-msvc\.zip",
        rf"\g<1>v{version}/{zip_name}",
        rendered,
        count=1,
    )
    rendered = re.sub(
        r"(InstallerUrl:\s*https://github\.com/nkmohit/shale/releases/download/)v[^/]+/shale-[^\s]+-x86_64\.msi",
        rf"\g<1>v{version}/{msi_name}",
        rendered,
        count=1,
    )
    rendered = rendered.replace("REPLACE_WITH_X86_64_WINDOWS_ZIP_SHA256", zip_sha)
    rendered = rendered.replace("REPLACE_WITH_X86_64_WINDOWS_MSI_SHA256", msi_sha)

    if "REPLACE_WITH_" in rendered:
        raise ValueError("unsubstituted placeholder remained in rendered winget.yaml")
    return rendered


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Render Homebrew Cask and WinGet manifests from SHA256SUMS.txt."
    )
    parser.add_argument("--version", required=True, help="Release version (without leading 'v')")
    parser.add_argument("--checksums", type=Path, required=True, help="Path to SHA256SUMS.txt")
    parser.add_argument(
        "--homebrew-template",
        type=Path,
        default=Path("packaging/homebrew/shale.rb"),
        help="Path to Homebrew cask template",
    )
    parser.add_argument(
        "--winget-template",
        type=Path,
        default=Path("packaging/windows/winget.yaml"),
        help="Path to WinGet manifest template",
    )
    parser.add_argument(
        "--output-dir",
        type=Path,
        required=True,
        help="Directory where rendered shale.rb and Shale.Shale.yaml are written",
    )
    args = parser.parse_args()

    digests = parse_sha256sums(args.checksums)
    args.output_dir.mkdir(parents=True, exist_ok=True)

    homebrew_rendered = render_homebrew(
        args.homebrew_template.read_text(encoding="utf-8"),
        args.version,
        digests,
    )
    homebrew_out = args.output_dir / "shale.rb"
    homebrew_out.write_text(homebrew_rendered, encoding="utf-8")

    winget_rendered = render_winget(
        args.winget_template.read_text(encoding="utf-8"),
        args.version,
        digests,
    )
    winget_out = args.output_dir / "winget.yaml"
    winget_out.write_text(winget_rendered, encoding="utf-8")

    print(f"Rendered {homebrew_out} and {winget_out} for v{args.version}")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (KeyError, ValueError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        raise SystemExit(1)
