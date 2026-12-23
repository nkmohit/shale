#!/usr/bin/env python3
"""Turn cargo-cyclonedx output into the SBOM attached to a Shale release.

cargo-cyclonedx only knows about Cargo dependencies and identifies workspace
crates by their absolute checkout path. This script records the WiX Toolset
version that built the MSI and replaces the checkout path with a stable one.
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path

WIX_PROPERTY = "shale:build:wix:version"


def finalize_sbom(text: str, source_root: str, wix_version: str) -> dict:
    root = Path(source_root).as_posix().strip("/")
    if not root:
        raise ValueError("source root must not be the filesystem root")
    bom = json.loads(text.replace(f"file:///{root}/", "file:///shale/"))
    if bom.get("bomFormat") != "CycloneDX" or not bom.get("components"):
        raise ValueError("input is not a CycloneDX SBOM with components")
    bom["metadata"].setdefault("properties", []).append(
        {"name": WIX_PROPERTY, "value": wix_version}
    )
    return bom


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--input", type=Path, required=True, help="cargo-cyclonedx JSON output")
    parser.add_argument("--output", type=Path, required=True, help="Path of the release SBOM")
    parser.add_argument("--source-root", required=True, help="Absolute path of the checkout")
    parser.add_argument("--wix-version", required=True, help="WiX Toolset version that built the MSI")
    args = parser.parse_args()
    if not args.wix_version.strip():
        parser.error("--wix-version must not be empty")

    bom = finalize_sbom(
        args.input.read_text(encoding="utf-8"), args.source_root, args.wix_version.strip()
    )
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(bom, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
