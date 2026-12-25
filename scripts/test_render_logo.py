"""Check the committed logo files. Run: python3 scripts/test_render_logo.py -v"""

import struct
import subprocess
import sys
import tempfile
import unittest
import xml.etree.ElementTree as ET
import zlib
from pathlib import Path

SCRIPT = Path(__file__).resolve().with_name("render_logo.py")
LOGO = SCRIPT.parent.parent / "assets/logo"
SIZES = (32, 64, 128, 256, 512, 1024)
# Written out again on purpose, so a wrong color in the script is caught.
PALETTE = {
    ".": (0, 0, 0, 0),
    "K": (0x14, 0x21, 0x3D, 255),
    "O": (0xFF, 0x91, 0x42, 255),
    "o": (0xD4, 0x65, 0x1E, 255),
    "l": (0xFF, 0xC7, 0x9A, 255),
    "W": (0xFF, 0xFF, 0xFF, 255),
    "n": (0x8E, 0x9D, 0xB5, 255),
    "M": (0x5B, 0x6B, 0x86, 255),
    "c": (0xFF, 0x5D, 0x5D, 255),
}


def expected_pixels():
    rows = (LOGO / "logo.map").read_text(encoding="ascii").splitlines()
    return [[PALETTE[char] for char in row] for row in rows]


def decode_png(data):
    """Decode the unfiltered 8-bit RGBA PNGs written by the script."""
    assert data[:8] == b"\x89PNG\r\n\x1a\n", "bad PNG signature"
    chunks, offset = [], 8
    while offset < len(data):
        (length,) = struct.unpack_from(">I", data, offset)
        kind = data[offset + 4 : offset + 8]
        body = data[offset + 8 : offset + 8 + length]
        (crc,) = struct.unpack_from(">I", data, offset + 8 + length)
        assert crc == zlib.crc32(kind + body), f"bad CRC in {kind}"
        chunks.append((kind, body))
        offset += 12 + length
    assert [kind for kind, _ in chunks] == [b"IHDR", b"IDAT", b"IEND"]
    width, height, *fmt = struct.unpack(">IIBBBBB", chunks[0][1])
    assert fmt == [8, 6, 0, 0, 0], "not a plain 8-bit RGBA PNG"
    raw = zlib.decompress(chunks[1][1])
    stride = 1 + width * 4
    assert len(raw) == stride * height, "wrong amount of pixel data"
    assert not any(raw[::stride]), "unexpected scanline filter"
    rows = [
        list(struct.iter_unpack("4B", raw[start + 1 : start + stride]))
        for start in range(0, len(raw), stride)
    ]
    return width, height, rows


class LogoTest(unittest.TestCase):
    def test_pngs_match_map_as_uniform_blocks(self):
        source = expected_pixels()
        for size in SIZES:
            with self.subTest(size=size):
                data = (LOGO / f"logo-{size}.png").read_bytes()
                width, height, pixels = decode_png(data)
                self.assertEqual((width, height), (size, size))
                scale = size // 32
                wrong = sum(
                    pixels[y][x] != source[y // scale][x // scale]
                    for y in range(size)
                    for x in range(size)
                )
                self.assertEqual(wrong, 0, "pixels differ from the map")

    def test_svg_is_crisp_and_matches_map(self):
        root = ET.parse(LOGO / "logo.svg").getroot()
        self.assertEqual(root.get("shape-rendering"), "crispEdges")
        self.assertEqual(root.get("viewBox"), "0 0 32 32")
        grid = [[PALETTE["."]] * 32 for _ in range(32)]
        for rect in root:
            self.assertEqual(rect.tag, "{http://www.w3.org/2000/svg}rect")
            x, y, w, h = (int(rect.get(k)) for k in ("x", "y", "width", "height"))
            color = (*bytes.fromhex(rect.get("fill")[1:]), 255)
            for row in range(y, y + h):
                for column in range(x, x + w):
                    self.assertEqual(grid[row][column], PALETTE["."], "overlap")
                    grid[row][column] = color
        self.assertEqual(grid, expected_pixels())

    def test_malformed_maps_fail_with_clear_errors(self):
        good = ["." * 32] * 32
        cases = {
            "expected 32 rows, found 31": good[1:],
            "expected 32 rows, found 33": [*good, good[0]],
            "row 1: expected 32 characters, found 31": ["." * 31, *good[1:]],
            "row 32: expected 32 characters, found 33": [*good[1:], "." * 33],
            "row 1, column 1: unknown character 'x'": ["x" + "." * 31, *good[1:]],
        }
        for message, rows in cases.items():
            with self.subTest(message), tempfile.TemporaryDirectory() as folder:
                path = Path(folder) / "bad.map"
                path.write_text("\n".join(rows) + "\n", encoding="ascii")
                result = subprocess.run(
                    [sys.executable, SCRIPT, path], capture_output=True, text=True
                )
                self.assertEqual(result.returncode, 1)
                self.assertIn(message, result.stderr)
                self.assertEqual(list(Path(folder).iterdir()), [path])


if __name__ == "__main__":
    unittest.main()
