"""Regenerate tiny exact RGB/RGBA Adam7 fixtures with Python's standard library.

Each 8x8 cell has land=48, water=2, ice=14, exercising all eight source
colors. RGBA alpha varies independently among 0, 1, 254, 255.
Run from any directory: python3 tests/fixtures/generate_rgb_aliases.py
"""
from pathlib import Path
import struct
import zlib

COLORS = [(0, 255, 255), (0, 0, 255), (255, 255, 255),
          (255, 0, 255), (255, 255, 0), (255, 0, 0)]
PASSES = [(0, 8, 0, 8), (4, 8, 0, 8), (0, 4, 4, 8), (2, 4, 0, 4),
          (0, 2, 2, 4), (1, 2, 0, 2), (0, 1, 1, 2)]


def pixel(x, y, rgba):
    cell = (y % 8) * 8 + x % 8
    rgb = (0, 0, 0) if cell < 48 else ((0, 255, 0) if cell < 50 else COLORS[(cell - 50) % 6])
    return bytes(rgb + (([0, 1, 254, 255][(x + y) % 4],) if rgba else ()))


def chunk(kind, data):
    return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))


for rgba in [False, True]:
    rows = bytearray()
    for xs, dx, ys, dy in PASSES:
        for y in range(ys, 16, dy):
            rows.append(0)  # PNG filter: none.
            for x in range(xs, 16, dx):
                rows.extend(pixel(x, y, rgba))
    header = struct.pack(">IIBBBBB", 16, 16, 8, 6 if rgba else 2, 0, 0, 1)
    png = (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header)
           + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b""))
    name = "interlaced_rgba_aliases_16x16.png" if rgba else "interlaced_rgb_aliases_16x16.png"
    Path(__file__).with_name(name).write_bytes(png)
