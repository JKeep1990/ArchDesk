"""Generates apps/archdesk/res/archdesk.ico (16/24/32/48 px BMP + 256 px PNG, 32-bit).

Design: blue rounded square with a white monitor outline, stand and cursor.
Run: python tools/make_icon.py  (standard library only)
"""
import struct
import sys
import zlib
from pathlib import Path


def pixel(x, y, n):
    """Returns (b, g, r, a) for pixel (x, y) of an n x n icon (top-down)."""
    fx, fy = (x + 0.5) / n, (y + 0.5) / n
    r = 0.2  # corner radius
    cx = min(max(fx, r), 1 - r)
    cy = min(max(fy, r), 1 - r)
    d = ((fx - cx) ** 2 + (fy - cy) ** 2) ** 0.5
    if d > r:
        return (0, 0, 0, 0)
    alpha = 255 if d < r - 1.0 / n else int(255 * max(0.0, (r - d) * n))
    bg = (0xEB, 0x63, 0x25, alpha)  # #2563EB
    t = max(1.0 / n, 0.07)  # stroke thickness
    inside_outer = 0.18 <= fx <= 0.82 and 0.22 <= fy <= 0.66
    inside_inner = 0.18 + t < fx < 0.82 - t and 0.22 + t < fy < 0.66 - t
    stand = 0.45 <= fx <= 0.55 and 0.66 <= fy <= 0.76
    base = 0.32 <= fx <= 0.68 and 0.76 <= fy <= 0.76 + t
    if (inside_outer and not inside_inner) or stand or base:
        return (255, 255, 255, alpha)
    ax, ay = fx - 0.42, fy - 0.32  # cursor arrow
    if 0 <= ay <= 0.24 and 0 <= ax <= ay * 0.7 and inside_inner:
        return (255, 255, 255, alpha)
    return bg


def bmp_entry(n):
    rows = []
    for y in range(n - 1, -1, -1):  # BMP rows are bottom-up
        rows.append(b"".join(struct.pack("BBBB", *pixel(x, y, n)) for x in range(n)))
    xor = b"".join(rows)
    mask_row = ((n + 31) // 32) * 4
    andmask = b"\x00" * (mask_row * n)
    header = struct.pack("<IiiHHIIiiII", 40, n, n * 2, 1, 32, 0, len(xor) + len(andmask), 0, 0, 0, 0)
    return header + xor + andmask


def png_entry(n):
    """PNG-compressed entry (allowed for 256 px since Vista); keeps the exe small."""
    raw = b"".join(
        b"\x00" + b"".join(bytes((p[2], p[1], p[0], p[3])) for p in (pixel(x, y, n) for x in range(n)))
        for y in range(n)
    )

    def chunk(tag, data):
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)

    ihdr = struct.pack(">IIBBBBB", n, n, 8, 6, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b"")


def main():
    sizes = [16, 24, 32, 48, 256]
    images = [png_entry(n) if n >= 256 else bmp_entry(n) for n in sizes]
    out = struct.pack("<HHH", 0, 1, len(sizes))
    offset = 6 + 16 * len(sizes)
    for n, img in zip(sizes, images):
        out += struct.pack("<BBBBHHII", n % 256, n % 256, 0, 0, 1, 32, len(img), offset)
        offset += len(img)
    out += b"".join(images)
    dst = Path(__file__).resolve().parent.parent / "apps" / "archdesk" / "res" / "archdesk.ico"
    dst.write_bytes(out)
    print(f"wrote {dst} ({len(out)} bytes)", file=sys.stderr)


if __name__ == "__main__":
    main()
