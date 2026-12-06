"""Draw the Explorer folder icons for Drive (cloud) and Vault (padlock) as multi-size .ico files.

No image library needed: shapes are signed-distance functions, rendered with supersampling and
stored as PNG entries inside the .ico (Windows Vista and later read those at every size).

    python tools/make_folder_icons.py      -> crates/app/icons/folder-drive.ico, folder-vault.ico
"""
import math
import struct
import zlib
from pathlib import Path

OUT = Path(__file__).resolve().parents[1] / "crates" / "app" / "icons"
SIZES = (16, 20, 24, 32, 40, 48, 64, 256)
SS = 4  # supersamples per axis


def rrect(x, y, x0, y0, x1, y1, r):
    """Signed distance to a rounded rectangle (negative inside)."""
    cx, cy = (x0 + x1) / 2, (y0 + y1) / 2
    hx, hy = (x1 - x0) / 2 - r, (y1 - y0) / 2 - r
    dx, dy = abs(x - cx) - hx, abs(y - cy) - hy
    return math.hypot(max(dx, 0), max(dy, 0)) + min(max(dx, dy), 0) - r


def circle(x, y, cx, cy, r):
    return math.hypot(x - cx, y - cy) - r


def cloud(x, y):
    return min(circle(x, y, 0.42, 0.615, 0.085), circle(x, y, 0.535, 0.565, 0.115),
               circle(x, y, 0.635, 0.63, 0.07), rrect(x, y, 0.335, 0.615, 0.705, 0.70, 0.042))


def padlock(x, y):
    body = rrect(x, y, 0.385, 0.56, 0.615, 0.745, 0.03)
    ring = abs(circle(x, y, 0.5, 0.56, 0.072)) - 0.022
    if y > 0.56:
        ring = max(ring, 1.0)  # only the upper half of the shackle
    legs = min(rrect(x, y, 0.406, 0.53, 0.45, 0.58, 0.0), rrect(x, y, 0.55, 0.53, 0.594, 0.58, 0.0))
    hole = min(circle(x, y, 0.5, 0.635, 0.026), rrect(x, y, 0.488, 0.635, 0.512, 0.69, 0.008))
    return max(min(body, ring, legs), -hole)


def hexrgb(h):
    return tuple(int(h[i:i + 2], 16) for i in (1, 3, 5))


def render(size, back, front, glyph):
    back, front, white = hexrgb(back), hexrgb(front), (255, 255, 255)
    rows = []
    for py in range(size):
        row = bytearray([0])  # PNG filter byte
        for px in range(size):
            acc = [0.0, 0.0, 0.0, 0.0]
            for sy in range(SS):
                for sx in range(SS):
                    x = (px + (sx + 0.5) / SS) / size
                    y = (py + (sy + 0.5) / SS) / size
                    col = None
                    if rrect(x, y, 0.06, 0.30, 0.94, 0.86, 0.07) <= 0:
                        col = white if glyph(x, y) <= 0 else front
                    elif min(rrect(x, y, 0.06, 0.17, 0.94, 0.80, 0.07), rrect(x, y, 0.06, 0.12, 0.43, 0.30, 0.05)) <= 0:
                        col = back
                    if col:
                        acc[0] += col[0]; acc[1] += col[1]; acc[2] += col[2]; acc[3] += 1
            n = acc[3]
            if n:
                row += bytes((round(acc[0] / n), round(acc[1] / n), round(acc[2] / n), round(255 * n / SS / SS)))
            else:
                row += b"\0\0\0\0"
        rows.append(bytes(row))
    return png(size, b"".join(rows))


def png(size, raw):
    def chunk(t, d):
        return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xFFFFFFFF)
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b""))


def ico(images):
    head = struct.pack("<HHH", 0, 1, len(images))
    offset = 6 + 16 * len(images)
    dirs, data = b"", b""
    for size, img in images:
        s = 0 if size >= 256 else size
        dirs += struct.pack("<BBBBHHII", s, s, 0, 0, 1, 32, len(img), offset + len(data))
        data += img
    return head + dirs + data


for name, back, front, glyph in (("drive", "#178a48", "#2fbf6a", cloud), ("vault", "#10473b", "#1c6b59", padlock)):
    path = OUT / f"folder-{name}.ico"
    path.write_bytes(ico([(s, render(s, back, front, glyph)) for s in SIZES]))
    (OUT / f"folder-{name}.png").write_bytes(render(256, back, front, glyph))
    print("wrote", path)
