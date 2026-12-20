#!/usr/bin/env python3
"""Render a tmux `capture-pane -e` text capture to a PNG, cell-faithfully.

Part of the P4 screenshot harness (scripts/p4-shots.sh, P4 §8/T11).
The harness drives the real --fake binary under tmux, captures panes
with escape sequences, and this script turns each capture into a PNG
preserving fg/bg/bold/reverse styling, plus a plain-text twin.

Usage:
    p4_shots_render.py CAPTURE.txt OUT.png [--plain PLAIN.txt]
    p4_shots_render.py --verify PNG        # exit 1 if the PNG is blank
"""
import re
import sys
import unicodedata
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

FONT_CANDIDATES = [
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
    "/System/Library/Fonts/Supplemental/DejaVuSansMono.ttf",
    "/System/Library/Fonts/Menlo.ttc",
]
FONT_SIZE = 15
PAD = 10
LINE_H = 19

ANSI16 = [
    (0, 0, 0), (128, 0, 0), (0, 128, 0), (128, 128, 0),
    (0, 0, 128), (128, 0, 128), (0, 128, 128), (192, 192, 192),
    (128, 128, 128), (255, 0, 0), (0, 255, 0), (255, 255, 0),
    (0, 0, 255), (255, 0, 255), (0, 255, 255), (255, 255, 255),
]

SGR_RE = re.compile(r"\x1b\[([0-9;]*)m")


def load_font(bold=False):
    for path in FONT_CANDIDATES:
        p = Path(path)
        if p.exists():
            if p.name == "Menlo.ttc":
                # macOS ships regular and bold as faces in one collection.
                return ImageFont.truetype(str(p), FONT_SIZE, index=1 if bold else 0)
            if bold:
                b = p.with_name(p.name.replace("SansMono.ttf", "SansMono-Bold.ttf"))
                if b.exists():
                    return ImageFont.truetype(str(b), FONT_SIZE)
            return ImageFont.truetype(str(p), FONT_SIZE)
    return ImageFont.load_default()


def parse_line(line):
    """Return list of (char, style) cells. style = dict(fg, bg, bold, reverse)."""
    cells = []
    style = {"fg": None, "bg": None, "bold": False, "reverse": False}
    pos = 0
    for m in SGR_RE.finditer(line):
        for ch in line[pos:m.start()]:
            cells.append((ch, dict(style)))
        codes = [int(c) if c else 0 for c in m.group(1).split(";")]
        i = 0
        while i < len(codes):
            c = codes[i]
            if c == 0:
                style = {"fg": None, "bg": None, "bold": False, "reverse": False}
            elif c == 1:
                style["bold"] = True
            elif c == 7:
                style["reverse"] = True
            elif c == 22:
                style["bold"] = False
            elif c == 27:
                style["reverse"] = False
            elif c == 39:
                style["fg"] = None
            elif c == 49:
                style["bg"] = None
            elif c in (38, 48):
                key = "fg" if c == 38 else "bg"
                if i + 1 < len(codes) and codes[i + 1] == 5 and i + 2 < len(codes):
                    style[key] = ANSI16[codes[i + 2] % 16]
                    i += 2
                elif i + 1 < len(codes) and codes[i + 1] == 2 and i + 4 < len(codes):
                    style[key] = tuple(codes[i + 2:i + 5])
                    i += 4
            elif 30 <= c <= 37:
                style["fg"] = ANSI16[c - 30]
            elif 40 <= c <= 47:
                style["bg"] = ANSI16[c - 40]
            elif 90 <= c <= 97:
                style["fg"] = ANSI16[c - 90 + 8]
            elif 100 <= c <= 107:
                style["bg"] = ANSI16[c - 100 + 8]
            i += 1
        pos = m.end()
    for ch in line[pos:]:
        cells.append((ch, dict(style)))
    return cells


def char_width(ch):
    return 2 if unicodedata.east_asian_width(ch) in ("W", "F") else 1


def render(txt_path, png_path, plain_path=None):
    raw_lines = Path(txt_path).read_text(encoding="utf-8").splitlines()
    parsed = [parse_line(line) for line in raw_lines]
    font = load_font()
    bold_font = load_font(bold=True)
    probe = ImageDraw.Draw(Image.new("RGB", (10, 10)))
    cw = probe.textlength("M", font=font) or 9.0
    cols = max((sum(char_width(c) for c, _ in cells) for cells in parsed), default=80)
    w = int(PAD * 2 + cols * cw)
    h = int(PAD * 2 + max(len(parsed), 1) * LINE_H)
    img = Image.new("RGB", (max(w, 10), max(h, 10)), (0, 0, 0))
    d = ImageDraw.Draw(img)
    plain_lines = []
    for row, cells in enumerate(parsed):
        y = PAD + row * LINE_H
        x = 0
        plain = ""
        for ch, style in cells:
            if ch == "\t":
                ch = " "
            plain += ch
            fg = style["fg"] if style["fg"] is not None else (235, 235, 235)
            bg = style["bg"] if style["bg"] is not None else (0, 0, 0)
            if style["reverse"]:
                fg, bg = bg, fg
            x0 = PAD + x * cw
            if bg != (0, 0, 0):
                d.rectangle([x0, y, x0 + cw * char_width(ch), y + LINE_H - 2], fill=bg)
            d.text((x0, y), ch, font=bold_font if style["bold"] else font, fill=fg)
            x += char_width(ch)
        plain_lines.append(plain.rstrip())
    img.save(png_path)
    if plain_path:
        Path(plain_path).write_text("\n".join(plain_lines) + "\n", encoding="utf-8")
    return img.size


def verify(png_path):
    """Blank = missing, tiny, single-colour, or (almost) all black."""
    p = Path(png_path)
    if not p.is_file() or p.stat().st_size < 500:
        return False
    try:
        img = Image.open(p).convert("RGB")
    except Exception:
        return False
    if img.width < 50 or img.height < 50:
        return False
    small = img.resize((max(1, img.width // 4), max(1, img.height // 4)))
    colors = small.getcolors(maxcolors=1 << 20) or []
    if len(colors) <= 1:
        return False
    total = small.width * small.height
    nonblack = sum(n for n, c in colors if c != (0, 0, 0))
    return (nonblack / total) > 0.002


def main(argv):
    if len(argv) >= 2 and argv[1] == "--verify":
        ok = verify(argv[2])
        print(f"{'OK ' if ok else 'BLANK/MISSING'} {argv[2]}")
        return 0 if ok else 1
    if len(argv) < 3:
        print("usage: p4_shots_render.py CAPTURE.txt OUT.png [--plain F] | --verify PNG",
              file=sys.stderr)
        return 2
    plain = None
    if "--plain" in argv:
        plain = argv[argv.index("--plain") + 1]
    size = render(argv[1], argv[2], plain)
    print(f"{argv[2]} {size}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
