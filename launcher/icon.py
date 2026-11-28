"""The launcher's icon, drawn here: a ring with a red dot running on it, on a dark blue tile.

The repository holds text only (docs/asset-policy.md), so the .ico is made at start into the
user's app data, never committed. Run: python -I launcher/icon.py <out.ico>
"""
import math
import struct
import sys

SIZES = (16, 20, 24, 32, 40, 48, 64, 256)
TILE = (17, 24, 42)
RING = (240, 242, 246)
DOT = (255, 98, 88)  # the overlay's red
DOT_AT = 45.0  # degrees, counter-clockwise from +x: the dot sits on the ring, top right


def mark(u, v, tile=TILE):
    """Colour at unit coordinates (0..1, y down), None outside the tile; no anti-aliasing here."""
    x, y = u - 0.5, 0.5 - v
    # rounded square tile
    q = max(abs(x), abs(y))
    r = 0.22
    dx, dy = max(abs(x) - (0.5 - r), 0.0), max(abs(y) - (0.5 - r), 0.0)
    if q > 0.5 or dx * dx + dy * dy > r * r:
        return None
    a = math.radians(DOT_AT)
    to_dot = math.hypot(x - 0.28 * math.cos(a), y - 0.28 * math.sin(a))
    if to_dot < 0.09:
        return DOT
    if to_dot < 0.135:  # a ring of tile around the dot cuts it out of the ring
        return tile
    if abs(math.hypot(x, y) - 0.28) < 0.05:
        return RING
    return tile


def render(n, tile=TILE):
    """n x n BGRA rows, top to bottom, 4x4 supersampled."""
    ss = 4
    rows = []
    for py in range(n):
        row = bytearray()
        for px in range(n):
            acc, hits = [0, 0, 0], 0
            for sy in range(ss):
                for sx in range(ss):
                    c = mark((px + (sx + 0.5) / ss) / n, (py + (sy + 0.5) / ss) / n, tile)
                    if c:
                        hits += 1
                        for i in range(3):
                            acc[i] += c[i]
            if hits:
                r, g, b = (acc[i] // hits for i in range(3))
                row += bytes((b, g, r, hits * 255 // (ss * ss)))
            else:
                row += b"\0\0\0\0"
        rows.append(bytes(row))
    return rows


def bmp_entry(n):
    # BMP entries, not PNG: Tk's .ico reader takes these
    rows = render(n)
    head = struct.pack("<IiiHHIIiiII", 40, n, 2 * n, 1, 32, 0, 0, 0, 0, 0, 0)
    mask = b"\0" * (((n + 31) // 32) * 4 * n)
    return head + b"".join(reversed(rows)) + mask


def write_ico(path, sizes=SIZES):
    blobs = [bmp_entry(n) for n in sizes]
    out = struct.pack("<HHH", 0, 1, len(sizes))
    off = 6 + 16 * len(sizes)
    for n, b in zip(sizes, blobs):
        out += struct.pack("<BBBBHHII", n % 256, n % 256, 0, 0, 1, 32, len(b), off)
        off += len(b)
    with open(path, "wb") as f:
        f.write(out + b"".join(blobs))


if __name__ == "__main__":
    write_ico(sys.argv[1])
