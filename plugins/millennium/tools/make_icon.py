"""Render Daisy's Mark #2 (crates/daisy-app/assets/soft-2.svg) to a multi-size Windows .ico, in pure Python.

    python make_icon.py <soft-2.svg> <out.ico> [sizes, default 16,24,32,48,64,128,256]

Only the SVG features the mark uses are supported: <circle>, <rect>, <g> with `fill` / `mask` / `transform`, a <mask>
of white / black shapes, and `rotate(a cx cy)` transforms. Anything else is an error (package.ps1 then ships no icon
rather than a wrong one). Each size is rendered directly (4x4 supersampling) and stored as a PNG entry (Vista+).
"""

import math
import re
import struct
import sys
import xml.etree.ElementTree as ET
import zlib

NS = "{http://www.w3.org/2000/svg}"


def parse_color(s):
    s = (s or "").strip()
    named = {"white": "#ffffff", "black": "#000000"}
    s = named.get(s.lower(), s)
    if re.fullmatch(r"#[0-9a-fA-F]{6}", s):
        return tuple(int(s[i:i + 2], 16) for i in (1, 3, 5))
    if re.fullmatch(r"#[0-9a-fA-F]{3}", s):
        return tuple(int(c * 2, 16) for c in s[1:])
    raise ValueError(f"unsupported colour {s!r}")


def parse_rotate(t):
    """`rotate(a cx cy)` / `rotate(a)` -> (cos, sin, cx, cy), or None for no transform."""
    if not t:
        return None
    m = re.fullmatch(r"\s*rotate\(\s*([-\d.]+)(?:[\s,]+([-\d.]+)[\s,]+([-\d.]+))?\s*\)\s*", t)
    if not m:
        raise ValueError(f"unsupported transform {t!r}")
    a = math.radians(float(m.group(1)))
    return math.cos(a), math.sin(a), float(m.group(2) or 0), float(m.group(3) or 0)


def shape(el):
    """A point test `inside(x, y)` for a <circle> / <rect> (its own transform applied)."""
    tag = el.tag.replace(NS, "")
    rot = parse_rotate(el.get("transform"))
    if tag == "circle":
        cx, cy, r = (float(el.get(k, 0)) for k in ("cx", "cy", "r"))
        if rot:  # rotating a circle only moves its centre
            c, s, ox, oy = rot
            cx, cy = ox + (cx - ox) * c - (cy - oy) * s, oy + (cx - ox) * s + (cy - oy) * c
        r2 = r * r
        return lambda x, y: (x - cx) ** 2 + (y - cy) ** 2 <= r2
    if tag == "rect":
        if rot:
            raise ValueError("rotated <rect> is not supported")
        x0, y0, w, h = (float(el.get(k, 0)) for k in ("x", "y", "width", "height"))
        return lambda x, y: x0 <= x <= x0 + w and y0 <= y <= y0 + h
    raise ValueError(f"unsupported element <{tag}>")


def load(svg_path):
    """(view box size, [(colour, [inside tests], mask test or None)]) in paint order."""
    root = ET.parse(svg_path).getroot()
    vb = [float(v) for v in root.get("viewBox", "0 0 64 64").split()]
    if vb[0] or vb[1] or vb[2] != vb[3]:
        raise ValueError("only a square viewBox at 0 0 is supported")
    masks = {}
    for m in root.iter(NS + "mask"):
        parts = [(parse_color(el.get("fill")) == (255, 255, 255), shape(el)) for el in m]

        def mask_test(x, y, parts=parts):
            on = False
            for white, inside in parts:
                if inside(x, y):
                    on = white
            return on

        masks[m.get("id")] = mask_test
    layers = []
    for el in root:
        tag = el.tag.replace(NS, "")
        if tag in ("title", "desc", "defs"):
            continue
        if tag == "g":
            if el.get("transform"):
                raise ValueError("transformed <g> is not supported")
            mask = None
            if el.get("mask"):
                mid = re.fullmatch(r"url\(#([^)]+)\)", el.get("mask")).group(1)
                mask = masks[mid]
            layers.append((parse_color(el.get("fill")), [shape(c) for c in el], mask))
        else:
            layers.append((parse_color(el.get("fill")), [shape(el)], None))
    return vb[2], layers


def render(view, layers, size, ss=4):
    """RGBA bytes (straight alpha), size x size."""
    scale = view / size
    out = bytearray(size * size * 4)
    n = ss * ss
    offs = [(i + 0.5) / ss for i in range(ss)]
    for py in range(size):
        for px in range(size):
            r = g = b = a = 0
            for oy in offs:
                y = (py + oy) * scale
                for ox in offs:
                    x = (px + ox) * scale
                    hit = None
                    for colour, tests, mask in layers:
                        if any(t(x, y) for t in tests) and (mask is None or mask(x, y)):
                            hit = colour
                    if hit:
                        r += hit[0]
                        g += hit[1]
                        b += hit[2]
                        a += 1
            i = (py * size + px) * 4
            if a:
                out[i:i + 4] = bytes((round(r / a), round(g / a), round(b / a), round(255 * a / n)))
    return bytes(out)


def png(rgba, size):
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF)

    rows = b"".join(b"\0" + rgba[y * size * 4:(y + 1) * size * 4] for y in range(size))
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(rows, 9)) + chunk(b"IEND", b""))


def ico(images):
    """images: [(size, png bytes)] -> .ico bytes."""
    header = struct.pack("<HHH", 0, 1, len(images))
    offset = 6 + 16 * len(images)
    entries, data = b"", b""
    for size, blob in images:
        dim = 0 if size >= 256 else size
        entries += struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(blob), offset + len(data))
        data += blob
    return header + entries + data


def main(argv):
    if len(argv) < 3:
        print(__doc__)
        return 2
    sizes = [int(s) for s in (argv[3] if len(argv) > 3 else "16,24,32,48,64,128,256").split(",")]
    view, layers = load(argv[1])
    images = [(s, png(render(view, layers, s), s)) for s in sizes]
    with open(argv[2], "wb") as f:
        f.write(ico(images))
    print(f"wrote {argv[2]} ({', '.join(map(str, sizes))} px)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
