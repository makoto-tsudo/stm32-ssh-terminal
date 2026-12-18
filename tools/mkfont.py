#!/usr/bin/env python3
"""Convert BDF fonts to the firmware font (fonts/jfont16.bin).

Usage:
    python tools/mkfont.py shnmk16.bdf [--latin1 shnm8x16a.bdf]
                           [--jisx0201 shnm8x16r.bdf] [-o fonts/jfont16.bin]

The first BDF gives the 16x16 full-width glyphs. The optional 8x16 fonts
give half-width glyphs:
  --latin1    ISO8859-1 font: Latin-1 (0x20-0x7E, 0xA0-0xFF), plus the
              xterm line-drawing glyphs X11 fonts keep in slots 1-31
              (box drawing, scan lines, <= >= pi != ...).
  --jisx0201  JIS X 0201 font: half-width katakana (0xA1-0xDF -> U+FF61..).

Intended for Shinonome (東雲) shnmk16.bdf (public domain); any BDF whose
glyphs are encoded as JIS X 0208 codes (CHARSET_REGISTRY "JISX0208.*",
ENCODING = 0x2121..0x7E7E) and are 16x16 works.

Only glyphs whose Unicode character is East Asian Wide/Fullwidth are kept:
the terminal draws those over two 8x16 cells. Ambiguous-width characters
(Greek, Cyrillic, ○, → ...) are narrow on Linux terminals and are skipped.

JIS codes are mapped with both the EUC-JP and the CP932 (Windows) tables,
so e.g. WAVE DASH U+301C and FULLWIDTH TILDE U+FF5E share one glyph.
Format: see term-core/src/jfont.rs.
"""

import argparse
import struct
import sys
import unicodedata


def jis_to_sjis(hi, lo):
    s1 = (hi + 1) // 2 + (0x70 if hi <= 0x5E else 0xB0)
    if hi % 2:
        s2 = lo + (0x1F if lo <= 0x5F else 0x20)
    else:
        s2 = lo + 0x7E
    return bytes([s1, s2])


def unicode_candidates(code):
    hi, lo = code >> 8, code & 0xFF
    out = []
    for raw, enc in ((bytes([hi | 0x80, lo | 0x80]), "euc_jp"), (jis_to_sjis(hi, lo), "cp932")):
        try:
            ch = raw.decode(enc)
        except UnicodeDecodeError:
            continue
        if len(ch) == 1 and ch not in out:
            out.append(ch)
    return out


# Unicode for the DEC special graphics that X11 ISO8859-1 fonts put in
# slots 1..31 (xterm convention).
X11_SLOTS = [
    0x25C6, 0x2592, 0x2409, 0x240C, 0x240D, 0x240A, 0x00B0, 0x00B1, 0x2424, 0x240B,
    0x2518, 0x2510, 0x250C, 0x2514, 0x253C, 0x23BA, 0x23BB, 0x2500, 0x23BC, 0x23BD,
    0x251C, 0x2524, 0x2534, 0x252C, 0x2502, 0x2264, 0x2265, 0x03C0, 0x2260, 0x00A3,
    0x00B7,
]


def parse_bdf(path, expect):
    glyphs = {}
    with open(path, encoding="latin-1") as f:
        lines = iter(f.read().splitlines())
    registry = ""
    for line in lines:
        if line.startswith("CHARSET_REGISTRY"):
            registry = line.split(None, 1)[1].strip('"').upper()
        if not line.startswith("STARTCHAR"):
            continue
        enc, bbx, rows = None, None, []
        for line in lines:
            if line.startswith("ENCODING"):
                enc = int(line.split()[1])
            elif line.startswith("BBX"):
                bbx = tuple(int(v) for v in line.split()[1:5])
            elif line.startswith("BITMAP"):
                for line in lines:
                    if line.startswith("ENDCHAR"):
                        break
                    rows.append(int(line, 16))
                break
        if enc is None or enc < 0 or bbx is None:
            continue
        w, h, xoff, yoff = bbx
        if w > 16 or h > 16:
            continue
        nbytes = (w + 7) // 8
        # Place the glyph in a 16x16 box (font ascent 14, descent 2 assumed
        # by shnmk16; BBX offsets are honoured relative to that).
        cell = [0] * 16
        top = 16 - 2 - (yoff + h)
        for i, r in enumerate(rows[:h]):
            y = top + i
            if 0 <= y < 16:
                bits = r << (16 - nbytes * 8) if nbytes == 1 else r
                cell[y] = (bits >> max(xoff, 0)) & 0xFFFF
        glyphs[enc] = cell
    if registry and not registry.startswith(expect):
        print(f"warning: {path}: CHARSET_REGISTRY is {registry}, expected {expect}", file=sys.stderr)
    return glyphs


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("bdf", help="16x16 JIS X 0208 font")
    ap.add_argument("--latin1", help="8x16 ISO8859-1 font")
    ap.add_argument("--jisx0201", help="8x16 JIS X 0201 font (half-width katakana)")
    ap.add_argument("-o", "--output", default="fonts/jfont16.bin")
    args = ap.parse_args()

    table = {}
    for code, cell in parse_bdf(args.bdf, "JISX0208").items():
        for ch in unicode_candidates(code):
            cp = ord(ch)
            if cp <= 0xFFFF and unicodedata.east_asian_width(ch) in ("W", "F"):
                table.setdefault(cp, cell)
    if not table:
        sys.exit("no usable glyphs found")

    narrow = {}
    if args.latin1:
        for code, cell in parse_bdf(args.latin1, "ISO8859").items():
            if 0x20 <= code <= 0x7E or 0xA0 <= code <= 0xFF:
                narrow[code] = cell
            elif 1 <= code <= 31:
                narrow.setdefault(X11_SLOTS[code - 1], cell)
    if args.jisx0201:
        for code, cell in parse_bdf(args.jisx0201, "JISX0201").items():
            if 0xA1 <= code <= 0xDF:
                narrow[0xFF61 + code - 0xA1] = cell
    for cp, cell in narrow.items():
        if any(row & 0xFF for row in cell):
            sys.exit(f"U+{cp:04X}: narrow glyph wider than 8 pixels")

    codes = sorted(table)
    ncodes = sorted(narrow)
    out = bytearray(b"JF16")
    out += struct.pack("<HH", len(codes), len(ncodes))
    for cp in codes:
        out += struct.pack("<H", cp)
    for cp in codes:
        for row in table[cp]:
            out += struct.pack(">H", row)
    for cp in ncodes:
        out += struct.pack("<H", cp)
    for cp in ncodes:
        out += bytes(row >> 8 for row in narrow[cp])
    with open(args.output, "wb") as f:
        f.write(out)
    print(f"{len(codes)} wide + {len(ncodes)} narrow glyphs, {len(out)} bytes -> {args.output}")


if __name__ == "__main__":
    main()
