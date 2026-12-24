#!/usr/bin/env python3
"""Check the subsystem, icon and version resources of a built ``shale.exe``.

Parses the PE file with the Python 3 standard library only, so it runs on any
host. Exits with status 1 and a reason when a requirement is not met.
"""

from __future__ import annotations

import argparse
from pathlib import Path
import struct
import sys

SUBSYSTEMS = {"windows": 2, "console": 3}
RT_ICON = 3
RT_GROUP_ICON = 14
RT_VERSION = 16
# GPUI loads the window icon with MAKEINTRESOURCE(1).
WINDOW_ICON_ID = 1
RESOURCE_DIRECTORY_INDEX = 2
REQUIRED_STRINGS = ("ProductName", "FileDescription", "FileVersion", "ProductVersion")


class CheckError(Exception):
    """The executable does not meet a release requirement."""


class PeImage:
    def __init__(self, data: bytes) -> None:
        self.data = data
        if data[:2] != b"MZ":
            raise CheckError("not a PE file: missing MZ header")
        (pe,) = struct.unpack_from("<I", data, 0x3C)
        if data[pe : pe + 4] != b"PE\0\0":
            raise CheckError("not a PE file: missing PE signature")
        (section_count,) = struct.unpack_from("<H", data, pe + 6)
        (optional_size,) = struct.unpack_from("<H", data, pe + 20)
        optional = pe + 24
        (magic,) = struct.unpack_from("<H", data, optional)
        if magic not in (0x10B, 0x20B):
            raise CheckError(f"unknown PE optional header magic {magic:#x}")
        (self.subsystem,) = struct.unpack_from("<H", data, optional + 68)

        self.sections = []
        for index in range(section_count):
            header = optional + optional_size + 40 * index
            _, address, raw_size, raw_offset = struct.unpack_from("<IIII", data, header + 8)
            self.sections.append((address, raw_size, raw_offset))

        # The data directories follow the PE32 (96 byte) or PE32+ (112 byte) fields.
        directories = optional + (112 if magic == 0x20B else 96)
        (directory_count,) = struct.unpack_from("<I", data, directories - 4)
        self.resource_rva = 0
        if directory_count > RESOURCE_DIRECTORY_INDEX:
            (self.resource_rva,) = struct.unpack_from("<I", data, directories + 8 * RESOURCE_DIRECTORY_INDEX)

    def offset(self, rva: int) -> int:
        for address, raw_size, raw_offset in self.sections:
            if address <= rva < address + raw_size:
                return raw_offset + rva - address
        raise CheckError(f"address {rva:#x} is outside every section")

    def _entries(self, directory: int) -> list[tuple[int, int]]:
        named, by_id = struct.unpack_from("<HH", self.data, directory + 12)
        return [struct.unpack_from("<II", self.data, directory + 16 + 8 * i) for i in range(named + by_id)]

    def resources(self) -> dict[tuple[int, int], bytes]:
        """Map (type, id) to data. Named resources keep their name offset as id."""
        found: dict[tuple[int, int], bytes] = {}
        if self.resource_rva == 0:
            return found
        root = self.offset(self.resource_rva)
        subdirectory = 0x7FFFFFFF
        for resource_type, type_entry in self._entries(root):
            for name, name_entry in self._entries(root + (type_entry & subdirectory)):
                for _language, leaf in self._entries(root + (name_entry & subdirectory)):
                    rva, size = struct.unpack_from("<II", self.data, root + leaf)
                    start = self.offset(rva)
                    found[(resource_type, name)] = self.data[start : start + size]
        return found


def _align4(offset: int) -> int:
    return (offset + 3) & ~3


def version_strings(data: bytes, offset: int = 0, end: int | None = None) -> dict[str, str]:
    """Collect the string values of a VS_VERSIONINFO block, at any depth."""
    strings: dict[str, str] = {}
    end = len(data) if end is None else end
    while offset + 6 <= end:
        length, value_length, value_type = struct.unpack_from("<HHH", data, offset)
        if length < 6:
            break
        block_end = min(offset + length, end)
        cursor = offset + 6
        while cursor + 2 <= block_end and data[cursor : cursor + 2] != b"\0\0":
            cursor += 2
        key = data[offset + 6 : cursor].decode("utf-16-le")
        value = _align4(cursor + 2)
        if value_type == 1 and value_length > 0:
            # The unit of value_length varies between resource compilers.
            text = data[value:block_end].decode("utf-16-le", "replace")
            strings[key] = text.split("\0", 1)[0]
        else:
            strings.update(version_strings(data, _align4(value + value_length), block_end))
        offset = _align4(offset + length)
    return strings


def check(data: bytes, subsystem: str, expected_version: str) -> None:
    image = PeImage(data)
    if image.subsystem != SUBSYSTEMS[subsystem]:
        raise CheckError(
            f"PE subsystem is {image.subsystem}, expected {SUBSYSTEMS[subsystem]} ({subsystem})"
        )

    resources = image.resources()
    group = resources.get((RT_GROUP_ICON, WINDOW_ICON_ID))
    if group is None:
        raise CheckError(f"no RT_GROUP_ICON resource with id {WINDOW_ICON_ID}")
    (icon_count,) = struct.unpack_from("<H", group, 4)
    if icon_count == 0:
        raise CheckError("the icon group is empty")
    for index in range(icon_count):
        (icon_id,) = struct.unpack_from("<H", group, 6 + 14 * index + 12)
        if not resources.get((RT_ICON, icon_id)):
            raise CheckError(f"the icon group refers to missing RT_ICON {icon_id}")

    version_info = resources.get((RT_VERSION, 1))
    if version_info is None:
        raise CheckError("no VERSIONINFO resource")
    strings = version_strings(version_info)
    for name in REQUIRED_STRINGS:
        if not strings.get(name, "").strip():
            raise CheckError(f"VERSIONINFO has no {name}")
    for name in ("FileVersion", "ProductVersion"):
        if strings[name] != expected_version:
            raise CheckError(f"{name} is {strings[name]!r}, expected {expected_version!r}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("exe", type=Path)
    parser.add_argument("--subsystem", choices=sorted(SUBSYSTEMS), default="windows")
    parser.add_argument("--expected-version", required=True)
    args = parser.parse_args()
    try:
        check(args.exe.read_bytes(), args.subsystem, args.expected_version)
    except (CheckError, OSError, struct.error) as error:
        print(f"::error::{args.exe}: {error}", file=sys.stderr)
        return 1
    print(f"{args.exe}: {args.subsystem} subsystem, icon and version {args.expected_version} verified")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
