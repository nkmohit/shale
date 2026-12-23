#!/usr/bin/env python3
"""Deterministic, zero-dependency icon generator for Shale desktop packages.

Renders the canonical Shale layered-strata geometric mark (matching
``packaging/assets/shale.svg``) into:
  - Windows multi-resolution ``.ico`` (16, 32, 48, 256 px PNG-in-ICO)
  - macOS ``.iconset`` directory (ready for ``iconutil -c icns``)
  - macOS ``.icns`` bundle directly (PNG-backed chunks)

Uses only the Python 3 standard library so it runs identically on Linux, macOS,
and Windows CI runners with no third-party imaging packages required.
"""

from __future__ import annotations

import argparse
import os
from pathlib import Path
import struct
import sys
import zlib


# Canonical colors from packaging/assets/shale.svg (r, g, b, alpha)
BG_COLOR = (0x12, 0x14, 0x17, 1.0)
LAYER_1_COLOR = (0x5C, 0xA8, 0xF6, 1.00)  # Top diamond (center y = 46)
LAYER_2_COLOR = (0x3B, 0x82, 0xF6, 0.85)  # Middle diamond (center y = 66)
LAYER_3_COLOR = (0x1D, 0x4E, 0xD8, 0.75)  # Bottom diamond (center y = 84)


def _in_rounded_rect(x: float, y: float, size: float = 128.0, radius: float = 28.0) -> bool:
    if x < 0.0 or x > size or y < 0.0 or y > size:
        return False
    cx = min(max(x, radius), size - radius)
    cy = min(max(y, radius), size - radius)
    dx = x - cx
    dy = y - cy
    return (dx * dx + dy * dy) <= (radius * radius)


def _in_diamond(x: float, y: float, cx: float, cy: float, rx: float = 36.0, ry: float = 20.0) -> bool:
    return (abs(x - cx) / rx + abs(y - cy) / ry) <= 1.0


def _over(dst: tuple[float, float, float, float], src: tuple[int, int, int, float]) -> tuple[float, float, float, float]:
    sr, sg, sb, sa = src[0] / 255.0, src[1] / 255.0, src[2] / 255.0, src[3]
    dr, dg, db, da = dst
    out_a = sa + da * (1.0 - sa)
    if out_a <= 0.0:
        return (0.0, 0.0, 0.0, 0.0)
    out_r = (sr * sa + dr * da * (1.0 - sa)) / out_a
    out_g = (sg * sa + dg * da * (1.0 - sa)) / out_a
    out_b = (sb * sa + db * da * (1.0 - sa)) / out_a
    return (out_r, out_g, out_b, out_a)


def _sample_pixel(x: float, y: float) -> tuple[float, float, float, float]:
    px = (0.0, 0.0, 0.0, 0.0)
    if _in_rounded_rect(x, y):
        px = _over(px, BG_COLOR)
    if _in_diamond(x, y, 64.0, 46.0):
        px = _over(px, LAYER_1_COLOR)
    if _in_diamond(x, y, 64.0, 66.0):
        px = _over(px, LAYER_2_COLOR)
    if _in_diamond(x, y, 64.0, 84.0):
        px = _over(px, LAYER_3_COLOR)
    return px


def render_rgba(size: int) -> bytes:
    """Render a ``size x size`` RGBA buffer with supersampled anti-aliasing."""
    samples = 4 if size <= 64 else (2 if size <= 256 else 1)
    inv_samples = 1.0 / samples
    inv_total = 1.0 / (samples * samples)
    scale = 128.0 / size

    out = bytearray(size * size * 4)
    idx = 0
    for py in range(size):
        for px in range(size):
            ar = ag = ab = aa = 0.0
            for sy in range(samples):
                uy = (py + (sy + 0.5) * inv_samples) * scale
                for sx in range(samples):
                    ux = (px + (sx + 0.5) * inv_samples) * scale
                    r, g, b, a = _sample_pixel(ux, uy)
                    ar += r * a
                    ag += g * a
                    ab += b * a
                    aa += a
            alpha = aa * inv_total
            if alpha > 0.0:
                r_out = int(min(255, max(0, round((ar * inv_total / alpha) * 255.0))))
                g_out = int(min(255, max(0, round((ag * inv_total / alpha) * 255.0))))
                b_out = int(min(255, max(0, round((ab * inv_total / alpha) * 255.0))))
                a_out = int(min(255, max(0, round(alpha * 255.0))))
            else:
                r_out = g_out = b_out = a_out = 0
            out[idx] = r_out
            out[idx + 1] = g_out
            out[idx + 2] = b_out
            out[idx + 3] = a_out
            idx += 4
    return bytes(out)


def _png_chunk(tag: bytes, data: bytes) -> bytes:
    crc = zlib.crc32(tag + data) & 0xFFFFFFFF
    return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)


def encode_png(size: int, rgba: bytes) -> bytes:
    """Encode an RGBA pixel buffer as a valid 32-bit PNG."""
    stride = size * 4
    raw = bytearray()
    for row in range(size):
        raw.append(0)  # Filter type 0 (None)
        start = row * stride
        raw.extend(rgba[start : start + stride])

    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    idat = zlib.compress(bytes(raw), level=9)
    return (
        b"\x89PNG\r\n\x1a\n"
        + _png_chunk(b"IHDR", ihdr)
        + _png_chunk(b"IDAT", idat)
        + _png_chunk(b"IEND", b"")
    )


def render_png_bytes(size: int, cache: dict[int, bytes]) -> bytes:
    if size not in cache:
        cache[size] = encode_png(size, render_rgba(size))
    return cache[size]


ICO_SIZES = [16, 32, 48, 256]


def write_ico(path: Path, cache: dict[int, bytes]) -> None:
    images = [(sz, render_png_bytes(sz, cache)) for sz in ICO_SIZES]
    header = struct.pack("<HHH", 0, 1, len(images))
    offset = 6 + 16 * len(images)
    entries = bytearray()
    payload = bytearray()
    for sz, png_data in images:
        dim = 0 if sz >= 256 else sz
        entries.extend(struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(png_data), offset))
        payload.extend(png_data)
        offset += len(png_data)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(header + bytes(entries) + bytes(payload))


def _png_pixels(png_data: bytes) -> bytes:
    """Return the decompressed scanlines of a PNG written by ``encode_png``."""
    offset = 8
    idat = b""
    while offset < len(png_data):
        (length,) = struct.unpack_from(">I", png_data, offset)
        if png_data[offset + 4 : offset + 8] == b"IDAT":
            idat += png_data[offset + 8 : offset + 8 + length]
        offset += 12 + length
    return zlib.decompress(idat)


def ico_matches_mark(path: Path, cache: dict[int, bytes]) -> bool:
    """Compare a committed ``.ico`` with the current mark.

    Pixels are compared rather than bytes because zlib builds may compress the
    same scanlines differently.
    """
    data = path.read_bytes()
    _, _, count = struct.unpack_from("<HHH", data)
    if count != len(ICO_SIZES):
        return False
    for index, size in enumerate(ICO_SIZES):
        width, height, _, _, _, _, length, offset = struct.unpack_from("<BBBBHHII", data, 6 + 16 * index)
        if (width or 256, height or 256) != (size, size):
            return False
        if _png_pixels(data[offset : offset + length]) != _png_pixels(render_png_bytes(size, cache)):
            return False
    return True


def write_iconset(iconset_dir: Path, cache: dict[int, bytes]) -> None:
    iconset_dir.mkdir(parents=True, exist_ok=True)
    mapping = [
        ("icon_16x16.png", 16),
        ("icon_16x16@2x.png", 32),
        ("icon_32x32.png", 32),
        ("icon_32x32@2x.png", 64),
        ("icon_128x128.png", 128),
        ("icon_128x128@2x.png", 256),
        ("icon_256x256.png", 256),
        ("icon_256x256@2x.png", 512),
        ("icon_512x512.png", 512),
        ("icon_512x512@2x.png", 1024),
    ]
    for filename, sz in mapping:
        (iconset_dir / filename).write_bytes(render_png_bytes(sz, cache))


def write_icns(path: Path, cache: dict[int, bytes]) -> None:
    # Modern macOS PNG-backed ICNS chunks supported on macOS 10.7+
    chunks = [
        (b"icp4", 16),
        (b"icp5", 32),
        (b"icp6", 64),
        (b"ic07", 128),
        (b"ic08", 256),
        (b"ic09", 512),
        (b"ic10", 1024),
        (b"ic11", 32),
        (b"ic12", 64),
        (b"ic13", 256),
        (b"ic14", 512),
    ]
    body = bytearray()
    for tag, sz in chunks:
        png_data = render_png_bytes(sz, cache)
        body.extend(tag + struct.pack(">I", 8 + len(png_data)) + png_data)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(b"icns" + struct.pack(">I", 8 + len(body)) + bytes(body))


def main() -> int:
    parser = argparse.ArgumentParser(description="Generate Shale desktop icons.")
    parser.add_argument("--ico", type=Path, help="Output path for Windows .ico")
    parser.add_argument("--check-ico", type=Path, help="Fail unless this .ico matches the current mark")
    parser.add_argument("--iconset", type=Path, help="Output directory for macOS .iconset")
    parser.add_argument("--icns", type=Path, help="Output path for macOS .icns")
    args = parser.parse_args()

    if not (args.ico or args.check_ico or args.iconset or args.icns):
        parser.error("at least one of --ico, --check-ico, --iconset, or --icns must be provided")

    cache: dict[int, bytes] = {}
    if args.ico:
        write_ico(args.ico, cache)
        print(f"Generated Windows icon: {args.ico} ({os.path.getsize(args.ico)} bytes)")
    if args.check_ico:
        if not ico_matches_mark(args.check_ico, cache):
            print(f"error: {args.check_ico} is out of date; regenerate it with --ico", file=sys.stderr)
            return 1
        print(f"Windows icon is up to date: {args.check_ico}")
    if args.iconset:
        write_iconset(args.iconset, cache)
        print(f"Generated macOS iconset: {args.iconset}")
    if args.icns:
        write_icns(args.icns, cache)
        print(f"Generated macOS icns: {args.icns} ({os.path.getsize(args.icns)} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
