#!/usr/bin/env python3
"""Render assets/logo/logo.map to an SVG and nearest-neighbor PNGs.

Usage: python3 scripts/render_logo.py [map file]
The outputs are written next to the map. Only the standard library is used.
"""

import struct
import sys
import zlib
from itertools import groupby
from pathlib import Path

GRID = 32
SIZES = (32, 64, 128, 256, 512, 1024)
COLORS = {
    ".": None,
    "K": "#14213D",
    "O": "#FF9142",
    "o": "#D4651E",
    "l": "#FFC79A",
    "W": "#FFFFFF",
    "n": "#8E9DB5",
    "M": "#5B6B86",
    "c": "#FF5D5D",
}
DEFAULT_MAP = Path(__file__).resolve().parent.parent / "assets/logo/logo.map"


def parse_map(text):
    """Return the map rows, or raise ValueError if the map is malformed."""
    rows = text.splitlines()
    if len(rows) != GRID:
        raise ValueError(f"expected {GRID} rows, found {len(rows)}")
    for y, row in enumerate(rows, 1):
        if len(row) != GRID:
            raise ValueError(f"row {y}: expected {GRID} characters, found {len(row)}")
        for x, char in enumerate(row, 1):
            if char not in COLORS:
                raise ValueError(f"row {y}, column {x}: unknown character {char!r}")
    return rows


def render_svg(rows):
    """Return an SVG with one rectangle per horizontal run of equal pixels."""
    lines = [
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{GRID}" height="{GRID}" '
        f'viewBox="0 0 {GRID} {GRID}" shape-rendering="crispEdges">'
    ]
    for y, row in enumerate(rows):
        x = 0
        for char, run in groupby(row):
            width = len(list(run))
            if COLORS[char]:
                lines.append(
                    f'<rect x="{x}" y="{y}" width="{width}" height="1" '
                    f'fill="{COLORS[char]}"/>'
                )
            x += width
    lines.append("</svg>")
    return "\n".join(lines) + "\n"


def rgba(char):
    color = COLORS[char]
    return bytes.fromhex(color[1:]) + b"\xff" if color else bytes(4)


def png_chunk(kind, data):
    checksum = zlib.crc32(kind + data)
    return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", checksum)


def render_png(rows, size):
    """Return an 8-bit RGBA PNG where each map pixel is a uniform square."""
    if size <= 0 or size % GRID:
        raise ValueError(f"size {size} is not a positive multiple of {GRID}")
    scale = size // GRID
    # Each scanline starts with filter type 0 (none).
    raw = b"".join(
        (b"\0" + b"".join(rgba(char) * scale for char in row)) * scale for row in rows
    )
    header = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + png_chunk(b"IHDR", header)
        + png_chunk(b"IDAT", zlib.compress(raw, 9))
        + png_chunk(b"IEND", b"")
    )


def main(argv):
    if len(argv) > 2:
        return "usage: render_logo.py [map file]"
    path = Path(argv[1]) if len(argv) == 2 else DEFAULT_MAP
    try:
        rows = parse_map(path.read_text(encoding="ascii"))
        path.with_suffix(".svg").write_text(render_svg(rows), encoding="ascii")
        for size in SIZES:
            output = path.with_name(f"{path.stem}-{size}.png")
            output.write_bytes(render_png(rows, size))
    except (OSError, ValueError) as error:
        return f"error: {path}: {error}"
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
