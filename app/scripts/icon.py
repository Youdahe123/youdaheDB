"""Draws the app icon: the youdaheDB mark (web/favicon.svg, three stacked
slabs) in white on --bg0, square. Standard library only.

    python3 app/scripts/icon.py OUT.png [SIZE]

Then, on macOS, from the 1024 px master (see app/README.md):
    sips -z N N master.png --out icons/NxN.png
    iconutil -c icns icon.iconset
"""
import struct
import sys
import zlib

BG = (0x0A, 0x0A, 0x0B)  # --bg0
# the favicon's three slabs: centre y and opacity, in its 24-unit box;
# each is a rhombus 18 wide and 5.2 tall centred at x = 12
SLABS = [(5.4, 1.0), (12.0, 0.62), (18.6, 0.32)]
HALF_W, HALF_H = 9.0, 2.6
SS = 4  # supersamples per axis


def coverage(ux, uy):
    """Alpha of white at one point of the 24-unit box (slabs don't overlap)."""
    for cy, a in SLABS:
        if abs(ux - 12) / HALF_W + abs(uy - cy) / HALF_H <= 1:
            return a
    return 0.0


def draw(size):
    # the mark is 18.4 units tall; it fills 62% of the icon
    scale = size * 0.62 / 18.4
    ox = size / 2 - 12 * scale
    oy = size / 2 - 12 * scale
    rows = []
    for y in range(size):
        row = bytearray([0])  # filter: none
        for x in range(size):
            a = 0.0
            for sy in range(SS):
                uy = (y + (sy + 0.5) / SS - oy) / scale
                for sx in range(SS):
                    ux = (x + (sx + 0.5) / SS - ox) / scale
                    a += coverage(ux, uy)
            a /= SS * SS
            row += bytes(round(c + (255 - c) * a) for c in BG) + b"\xff"
        rows.append(bytes(row))
    return b"".join(rows)


def png(size, raw):
    def chunk(kind, data):
        body = kind + data
        return struct.pack(">I", len(data)) + body + struct.pack(">I", zlib.crc32(body))

    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)  # 8-bit RGBA
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr)
            + chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b""))


def ico(pngs):
    """An .ico holding PNG images (Windows Vista and later read these)."""
    head = struct.pack("<HHH", 0, 1, len(pngs))
    offset = 6 + 16 * len(pngs)
    entries, blobs = b"", b""
    for size, data in pngs:
        dim = 0 if size >= 256 else size
        entries += struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(data), offset)
        offset += len(data)
        blobs += data
    return head + entries + blobs


if __name__ == "__main__":
    if sys.argv[1] == "--ico":
        # --ico OUT.ico IN.png...  (sizes read from each PNG's header)
        out, ins = sys.argv[2], sys.argv[3:]
        pngs = []
        for path in ins:
            data = open(path, "rb").read()
            pngs.append((struct.unpack(">I", data[16:20])[0], data))
        open(out, "wb").write(ico(pngs))
    else:
        size = int(sys.argv[2]) if len(sys.argv) > 2 else 1024
        open(sys.argv[1], "wb").write(png(size, draw(size)))
