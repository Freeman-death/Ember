#!/usr/bin/env python3
"""Generate P4 TUI design showcase frames (TXT golden + SVG + PNG if PIL + HTML board).

Design-only artifact generator for kanban t_4367b5c3. Every frame is a grid of
terminal cells: cols x rows, each line <= cols codepoints, last line is the
bottom line / overlay foot. Fixture numbers are ILLUSTRATIVE (see SHOWCASES.md).
Run: python3 build_showcases.py   (from this directory)
"""
import html, os, sys
from pathlib import Path

OUT = Path(__file__).resolve().parent
BASE_SHA = "c59456df399c7d1bc252e2ed3562180dbda12ea9"

# --- tokens (freestyle, D1 owner decision 2026-12-09) -------------------------
# Strictly monochrome: NO hue anywhere. Emphasis = inversion / bold / density.
# Freestyle tokens: bg #000, text #fff, muted #b0b0b0, hairline #393939,
# subtle fill #141414, control border #666, dialog border #888, disabled #808080/#999.
# Terminal mapping (see SHOWCASES.md): white/grey on black; reversed cells for
# selection / focus / primary action; hairlines at the #393939-equivalent grey.
COL = {
    "w": "#ffffff",   # --text: primary white
    "m": "#b0b0b0",   # --muted: hints, meta, tool lines, placeholder
    "d": "#808080",   # disabled grey: diff underlay only (non-text decoration)
    "h": "#393939",   # --border: prompt hairlines (full width)
    "dlg": "#888888", # dialog border grey (freestyle dialog token)
    "inv": "#000000", # inverted cell: black glyph on white fill (selection, primary key)
    "s1": "#ffffff", "s2": "#cccccc", "s3": "#b0b0b0",
    "s4": "#8a8a8a", "s5": "#666666", "s6": "#4a4a4a",
}
INV_BG = "#ffffff"
FONT = "DejaVu Sans Mono, ui-monospace, SFMono-Regular, Menlo, Consolas, monospace"

# --- finalized wordmark (P4 sec.10c): 5-row dotted EMBER, U+25CF -------------
# 4-wide letters (M 5 wide), 1-cell inter-letter gap. Row strings are the engineer golden (rtrimmed).
LETTERS = {
    "E": ["1111", "1000", "1110", "1000", "1111"],
    "M": ["10001", "11011", "10101", "10001", "10001"],
    "B": ["1110", "1001", "1110", "1001", "1110"],
    "R": ["1110", "1001", "1110", "1100", "1001"],
}
def wordmark():
    rows = []
    for r in range(5):
        cells = " ".join("".join("\u25cf" if c == "1" else " " for c in LETTERS[ch][r]) for ch in "EMBER")
        rows.append(cells.rstrip())
    return rows
WORDMARK = wordmark()
assert len(WORDMARK) == 5 and all(len(x) <= 25 for x in WORDMARK), WORDMARK

PLACEHOLDER = "Ask Ember to build features, fix bugs, or work on your code"
MODEL = "deepseek/deepseek-chat"          # fixture id (illustrative)
WS_LINE = "Ember \u00b7 deepseek/deepseek-chat"  # <workspace basename> \u00b7 <provider/model>

def L(*spans): return list(spans)          # line = [(style, text), ...]
def plain(line): return "".join(t for _, t in line) if isinstance(line, list) else line

# Explicit assembler used by every non-overlay frame.
def frame(cols, rows, above, input_spans, bottom):
    # above = transcript/empty content; then hairline, input, hairline, bottom
    body = rows - 4
    assert len(above) <= body, f"above {len(above)} > room {body} in {cols}x{rows}"
    lines = list(above) + [[] for _ in range(body - len(above))]
    lines.append(L(("h", "\u2500" * cols)))
    lines.append(input_spans)
    lines.append(L(("h", "\u2500" * cols)))
    lines.append(bottom)
    for ln in lines:
        assert len(plain(ln)) <= cols, f"overflow {len(plain(ln))}>{cols}: {plain(ln)!r}"
    return lines

def overlay_frame(cols, rows, lines, foot):
    body = rows - 1
    assert len(lines) <= body, f"overlay {len(lines)} > {body}"
    out = list(lines) + [[] for _ in range(body - len(lines))] + [foot]
    for ln in out:
        assert len(plain(ln)) <= cols, f"overflow {len(plain(ln))}>{cols}: {plain(ln)!r}"
    return out

def bottom(cols, left_spans, right=""):
    left = plain(left_spans)
    gap = cols - len(left) - len(right)
    assert gap >= 1, f"bottom overflow: {left!r} + {right!r} in {cols}"
    return list(left_spans) + [("m", " " * gap + right)] if right else list(left_spans)

def empty_block(version="v0.1.0"):
    return ([L(("w", r)) for r in WORDMARK]
            + [[] , L(("w", "Ember for Terminal")), L(("m", version)), L(("m", WS_LINE))])

PROMPT_EMPTY = L(("m", "\u203a "), ("m", PLACEHOLDER))
def idle_bottom(c):  # D2: known-limit fixture shows ctx 0% from session start
    return bottom(c, L(("w", MODEL), ("m", " \u00b7 ctx "), ("w", "\u2591\u2591\u2591\u2591"), ("m", " 0%")), "/help")
IDLE_BOTTOM = idle_bottom

FRAMES = []  # dict(id, scenario, title, cols, rows, note, lines)

def add(fid, scen, title, cols, rows, lines, note):
    FRAMES.append(dict(id=fid, scen=scen, title=title, cols=cols, rows=rows,
                       lines=lines, note=note))

# S1 cold start, wide (120x40): T1 golden at desktop size is 200x50 in P4 sec.7;
# 120x40 is the board's wide size -- SHOWCASES.md maps both.
add("s1-cold-start-120x40", "S1 (\u00a71.1, T1)", "Cold start / empty state \u2014 wide", 120, 40,
    frame(120, 40, empty_block(), PROMPT_EMPTY, IDLE_BOTTOM(120)),
    "Devin frame (D1+D2): small dotted wordmark top-left, Ember for Terminal + version beneath, exactly one muted workspace\u00b7model line; transcript otherwise empty. Bottom (D2, known limit): model + ctx \u2591\u2591\u2591\u2591 0% from session start, right hint /help. No TPS filler.")
add("s1-cold-start-80x24", "S1/S7 (\u00a71.1-1.3, T1/T6)", "Cold start / empty state \u2014 narrow 80\u00d724", 80, 24,
    frame(80, 24, empty_block(), PROMPT_EMPTY, IDLE_BOTTOM(80)),
    "Same block, nothing clipped; hairlines full 80; right hint /help kept. Placeholder fits one line at 80 (63 cells incl. prompt glyph).")

# S1 NO_COLOR (T9): same text, zero styling differentiation in product buffer.
add("s1-nocolor-80x24", "S1/NO_COLOR (\u00a71.4, T9)", "Cold start with NO_COLOR=1", 80, 24,
    frame(80, 24, empty_block(), PROMPT_EMPTY, IDLE_BOTTOM(80)),
    "Rendered identically here (monochrome file); product contract: NO_COLOR => fg/bg attributes all cleared (T9), layout/glyphs unchanged.")

# S2 streaming
def s2_top(cols):
    return [
        L(("m", "\u203a fix the failing test in Cargo.toml"), ),
        [],
        L(("w", "Found it \u2014 the lock step reads the manifest twice.")),
        L(("w", "Reading the manifest and the failing test now.")),
        L(("m", "\u2713 read Cargo.toml")),
        L(("m", "\u2713 search unwrap() in src/")),
        L(("w", "Patching the unwrap to a checked lookup, then running tests.")),
        L(("m", "\u2717 shell cargo test (fixture) \u2026 denied")),  # illustrative denied call, muted not red
        L(("w", " continuing with the patch; tests will run after approval.")),
    ]
def s2_bottom(cols):
    return bottom(cols, L(("w", MODEL), ("m", " \u00b7 42 tok/s \u00b7 ctx "), ("w", "\u2593\u2591\u2591\u2591"), ("m", " 18%")), "ctrl+c stop")
add("s2-streaming-120x40", "S2 (\u00a71.3/1.5, \u00a74, T2)", "Streaming turn \u2014 wide", 120, 40,
    frame(120, 40, s2_top(120), L(("m", "\u203a ")), s2_bottom(120)),
    "Thinking hidden: NO thinking line rendered (buffered, ctrl+g). Tool calls one muted line each, \u2713/\u2717 in muted grey. Bottom: model (white) + live tok/s + ctx meter (white blocks; >80% would invert/bolden, never hue \u2014 D1); right hint is ctrl+c stop only.")
add("s2-streaming-80x24", "S2/S7 (\u00a74, T2/T6)", "Streaming turn \u2014 narrow 80\u00d724", 80, 24,
    frame(80, 24, s2_top(80), L(("m", "\u203a ")), s2_bottom(80)),
    "At 80 the transcript lines wrap by the product, never overflow; frame shows first-screen state. Bottom still fits on one line (no second status line).")

# S3 approval: transcript + diff underlay (disabled grey), dialog-grey-bordered dialog
def s3_frame(cols, rows):
    diff = [
        L(("m", "\u203a apply the manifest fix")),
        [],
        L(("d", "  src/agent.rs")),
        L(("m", "- let cfg = load().unwrap();")),
        L(("w", "+ let cfg = load().ok_or(eyre!(\"no config\"))?;")),
        L(("d", "  src/agent.rs  (diff underlay \u2014 dimmed)")),
        [],
    ]
    outer = cols - 8          # incl. border glyphs; 4-cell margins each side
    inner = outer - 4         # text width: border + space on each side
    def box(text, style="w", border=False):
        if border:
            return L(("dlg", "\u250c" + "\u2500" * (outer - 2) + "\u2510"))
        assert len(text) <= inner, text
        return L(("dlg", "\u2502 "), (style, text + " " * (inner - len(text))), ("dlg", " \u2502"))
    dlg = [box("", border=True),
           box("approve write?  src/agent.rs"),
           box("tool: write   path: src/agent.rs"),
           box("args: {\"path\": \"src/agent.rs\","),
           box("  \"content\": \"let cfg = load().ok_or(eyre!(\\\"no config\\\"))?;\"}"),
           box("full args shown \u2014 nothing truncated (T4)"),
           box("esc deny \u2014 fail-closed (D3)"),
           box(""),
           L(("dlg", "\u2502 "), ("inv", "y"), ("w", " approve      "), ("m", "n"), ("w", " deny   "), ("m", "esc"), ("w", " deny"), ("m", " " * (inner - 32)), ("dlg", " \u2502")),
           L(("dlg", "\u2514" + "\u2500" * (outer - 2) + "\u2518"))]
    margin = " " * 4
    dlg2 = []
    for ln in dlg:
        dlg2.append(L(("m", margin)) + ln)
    above = diff + dlg2
    return frame(cols, rows, above, PROMPT_EMPTY, IDLE_BOTTOM(cols))

add("s3-approval-120x40", "S3 (\u00a71.4b, \u00a72 TuiApprover, T4)", "Approval dialog over diff \u2014 wide", 120, 40,
    s3_frame(120, 40),
    "Dialog border = freestyle dialog grey #888 (D1); y key inverted = primary action; esc = deny, fail-closed (D3). Full args on wrapped lines, never truncated in the dialog. Diff underlay dimmed above; prompt/bottom remain, inactive.")
add("s3-approval-80x24", "S3/S7 (T4/T6)", "Approval dialog over diff \u2014 narrow 80\u00d724", 80, 24,
    s3_frame(80, 24),
    "Dialog = 72 cells wide at 80 (4-cell margins). Args wrap inside the border; border/hairlines/bottom intact.")

# S4 /context
SEGS = [  # name, bytes, shade style, block glyph
    ("System prompt",        12400, "s1", "\u2588"),
    ("Scoped memory (3 rows)", 3100, "s2", "\u2593"),
    ("Activated skills",      6200, "s3", "\u2592"),
    ("Skill catalogue",       1800, "s4", "\u2591"),
    ("Tool definitions",      9600, "s5", "\u2588"),
    ("Conversation history (12 msgs)", 21900, "s6", "\u2593"),
]
TOTAL_B = sum(b for _, b, _, _ in SEGS)          # 55000
LIMIT_TOK = 128000                               # fixture provider limit (tokens)
TOTAL_TOK_EST = TOTAL_B // 4                     # 13750 (may be fractional per seg; per-seg = bytes/4)
def pct(n, d): return round(1000 * n / d) / 10

def seg_bar(cols):
    # proportional to bytes, total width cols-4, glyph per segment (shades above)
    width = cols - 4
    spans, used = [], 0
    for i, (_, b, st, g) in enumerate(SEGS):
        n = width if i == len(SEGS) - 1 else round(width * b / TOTAL_B)
        n = max(1, n)
        spans.append((st, g * n)); used += n
    # fix rounding drift on last segment
    drift = width - used
    if drift:
        st, t = spans[-1]; glyph = SEGS[-1][3]
        spans[-1] = (st, glyph * max(1, len(t) + drift))
    return spans

def s4_lines(cols, known=True):
    lines = [L(("w", "/context")), L(("m", "esc to return \u2014 transcript and scroll preserved"))]
    lines.append([])
    lines.append(L(("m", "  ")) + seg_bar(cols))
    lines.append([])
    for name, b, st, _g in SEGS:
        tok = b / 4
        tok_s = f"{tok:,.0f}" if tok == int(tok) else f"{tok:,.1f}"
        row = f"{name:<34} {b:>7,} B  \u2248{tok_s:>6} tok  {pct(b, TOTAL_B):>4}%"
        lines.append(L(("w", row[:34]), ("m", row[34:])))
    lines.append([])
    if known:
        used_pct = pct(TOTAL_TOK_EST, LIMIT_TOK)
        head_tok = LIMIT_TOK - TOTAL_TOK_EST
        lines.append(L(("w", f"{'Headroom':<34}"), ("m", f" limit {LIMIT_TOK:,} tok (provider) \u00b7 used \u2248{TOTAL_TOK_EST:,} tok est \u00b7 {used_pct}%")))
        lines.append(L(("m", " bytes exact \u00b7 \u2248tokens estimated at 4 chars/token; provider-reported usage is exact in /usage")))
    else:
        lines.append(L(("w", f"{'Headroom':<34}"), ("w", " context limit unknown for this model")))
        lines.append(L(("m", " no meter, no % \u2014 never invented (\u00a73). \u2248tokens at 4 chars/token")))
    return lines

add("s4-context-120x40", "S4 (\u00a73, T3)", "/context overlay, known limit \u2014 wide", 120, 40,
    overlay_frame(120, 40, s4_lines(120, True),
                  L(("m", "esc close \u00b7 alt+c \u00b7 /usage for exact provider numbers"))),
    "Fixture bytes sum 55,000 B; \u2248tok = bytes/4 labeled estimate (D2). Row % = share of used prompt. Bar proportional to bytes, grey/block-density shades only (no hue); if one segment >50% its blocks invert (D1) \u2014 none here.")
add("s4-context-unknown-80x24", "S4/S7 (\u00a73 unknown-limit, T3/T6)", "/context overlay, UNKNOWN limit \u2014 narrow 80\u00d724", 80, 24,
    overlay_frame(80, 24, s4_lines(80, False),
                  L(("m", "esc close \u00b7 alt+c"))),
    "Unknown-limit state called out verbatim: 'context limit unknown for this model'; headroom has no number, total % omitted, bottom-line ctx meter would hide itself (\u00a71.3/\u00a73). At 80 the segment rows keep one line each (name col shrinks before bytes/\u2248tok are cut).")

# S5 /model picker
MODELS = [
    ("deepseek/deepseek-chat", "128k ctx \u00b7 $0.14/$0.28 \u00b7 recent", False),
    ("openrouter/auto", "200k ctx \u00b7 varies", False),
    ("qwen/qwen3-coder", "256k ctx \u00b7 free", False),
    ("meta-llama/llama-4", "1M ctx \u00b7 $0.20/$0.20", False),
]
def s5_lines(cols):
    lines = [L(("w", "/model"), ("m", "   type to filter \u00b7 enter select \u00b7 esc cancel")),
             L(("m", "\u203a "), ("w", "deep"))]
    # selected = first (recent pre-highlighted); inverted selection (D1)
    for mid, meta, _ in MODELS:
        sel = mid == MODELS[0][0]
        txt = f"{mid}   {meta}"
        assert len(txt) + 3 <= cols, txt
        if sel:  # D1: selection = inverted cells (black on white), never hue
            lines.append(L(("inv", "\u203a " + mid), ("m", f"   {meta}")))
        else:
            lines.append(L(("m", "  "), ("w", mid), ("m", f"   {meta}")))
    lines.append([])
    if cols >= 100:
        lines.append(L(("m", "meta = provider-reported ctx/price when known; absent meta renders as nothing, never filler")))
    else:
        lines.append(L(("m", "meta = provider-reported ctx/price when known;")))
        lines.append(L(("m", "absent meta renders as nothing, never filler")))
    return lines
add("s5-model-120x40", "S5 (\u00a75 /model alt+m, T5)", "/model picker \u2014 wide", 120, 40,
    overlay_frame(120, 40, s5_lines(120), L(("m", "enter persist \u00b7 esc cancel (no change)"))),
    "Selection = inverted marker + model id only (black on white, D1). Filter narrows live; enter persists via existing selection flow; esc cancels unchanged (T5).")
add("s5-model-80x24", "S5/S7 (T5/T6)", "/model picker \u2014 narrow 80\u00d724", 80, 24,
    overlay_frame(80, 24, s5_lines(80), L(("m", "enter persist \u00b7 esc cancel"))),
    "At 80 meta follows the model id on the same row if it fits, else wraps below the id \u2014 never clipped mid-token (T6).")

# S6 /help: two muted columns wide; stacked narrow
CMDS = ["/model", "/context", "/usage", "/sessions", "/memory", "/tools", "/skills",
        "/status", "/stop <id>", "/purge <id>", "/new", "/clear", "/help", "/quit, /exit"]
KEYS = ["enter send", "shift+enter newline", "ctrl+c stop/exit", "ctrl+g thinking",
        "ctrl+o tool detail", "ctrl+l clear view", "alt+m/c/u/s/r overlays", "esc close"]
def help_wide(cols):
    left_w = 56
    lines = [L(("w", "/help")), [],
             [("w", f"{'commands':<{left_w}}"), ("w", "shortcuts")]]
    for i in range(max(len(CMDS), len(KEYS))):
        l = CMDS[i] if i < len(CMDS) else ""
        r = KEYS[i] if i < len(KEYS) else ""
        lines.append(L(("m", f"{l:<{left_w}}")) + (L(("m", r)) if r else []))
    return lines
def help_narrow(cols):
    lines = [L(("w", "/help")), [], L(("w", "commands"))]
    lines += [L(("m", c)) for c in CMDS[:10]]
    lines.append(L(("w", "shortcuts")))
    lines += [L(("m", k)) for k in KEYS[:6]]
    return lines
add("s6-help-120x40", "S6 (\u00a75 /help, ? idle)", "/help overlay, two columns \u2014 wide", 120, 40,
    overlay_frame(120, 40, help_wide(120), L(("m", "esc close \u00b7 full tables scroll (\u00a75)"))),
    "Two MUTED columns (commands | shortcuts); headings white. Full \u00a75 tables are the content source \u2014 this frame is the layout, scrollable at 40 rows.")
add("s6-help-80x24", "S6/S7 (T6)", "/help overlay, stacked \u2014 narrow 80\u00d724", 80, 24,
    overlay_frame(80, 24, help_narrow(80), L(("m", "esc close \u00b7 scroll for all commands"))),
    "Narrow adaptation: columns STACK (commands then shortcuts), first screenful shown, pgup/pgdn scrolls. Stacking \u2260 clipping.")

# S8 denied / error
def s8_top():
    return [
        L(("m", "\u203a run the tests")),
        [],
        L(("w", "Running the test suite now.")),
        L(("m", "\u2717 shell cargo test \u2026 denied")),
        L(("m", "\u00b7 tool denied by approver \u2014 turn continues (\u00a75/T4 'n')")),
        L(("w", "Understood \u2014 continuing without shell access.")),
        L(("w", "The patch itself does not need a test run to review:")),
        L(("m", "\u2713 read src/agent.rs")),
        L(("w", "Approve the shell tool, or paste the test output, to continue.")),
    ]
add("s8-denied-120x40", "S8 (\u00a71.5, T4)", "Denied-tool / error state \u2014 wide", 120, 40,
    frame(120, 40, s8_top(), PROMPT_EMPTY, bottom(120, L(("w", MODEL), ("m", " \u00b7 ctx "), ("w", "\u2591\u2591\u2591\u2591"), ("m", " 0%")), "/help")),
    "Denial = one muted \u2717 line + one muted \u00b7 notice; no hue, no error panel/second status line. Turn continues in transcript. Idle right hint returns to /help; ctx 0% already shown from session start (D2).")
add("s8-denied-80x24", "S8/S7 (T6)", "Denied-tool / error state \u2014 narrow 80\u00d724", 80, 24,
    frame(80, 24, s8_top(), PROMPT_EMPTY, bottom(80, L(("w", MODEL), ("m", " \u00b7 ctx "), ("w", "\u2591\u2591\u2591\u2591"), ("m", " 0%")), "/help")),
    "Narrow: same lines; ctx \u2591\u2591\u2591\u2591 0% because the fixture model limit is known (D2, shown from session start). If limit unknown the whole ctx segment renders as nothing and /context shows the unknown-limit line.")

# --- renderers ---------------------------------------------------------------
def spans_of(line):
    return line if isinstance(line, list) else L(("w", line))

def write_txt(fr):
    txt = []
    for ln in fr["lines"]:
        txt.append(plain(ln).rstrip())
    path = OUT / f'{fr["id"]}.txt'
    path.write_text("\n".join(txt) + "\n", encoding="utf-8")
    return path

def write_svg(fr):
    cw, ch, pad = 12, 24, 16
    w, h = fr["cols"] * cw + pad * 2, fr["rows"] * ch + pad * 2 + 34
    parts = [f'<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}" role="img">',
             f'<title>{html.escape(fr["title"])} \u2014 {fr["scen"]} (fixture values illustrative)</title>',
             f'<rect width="100%" height="100%" fill="#141414"/>',
             f'<rect x="{pad}" y="{pad}" width="{fr["cols"]*cw}" height="{fr["rows"]*ch}" fill="#000000"/>']
    for ri, ln in enumerate(fr["lines"]):
        x = pad
        for st, t in spans_of(ln):
            if not t: continue
            if st == "inv":  # inverted cell: white fill, black glyphs
                parts.append(f'<rect x="{x}" y="{pad + ri*ch}" width="{len(t)*cw}" height="{ch}" fill="{INV_BG}"/>')
            fill = COL.get(st, "#ffffff")
            parts.append(f'<text x="{x}" y="{pad + (ri+1)*ch - 5}" font-family="{FONT}" font-size="20" fill="{fill}" textLength="{len(t)*cw}" lengthAdjust="spacingAndGlyphs" xml:space="preserve">{html.escape(t)}</text>')
            x += len(t) * cw
    parts.append(f'<text x="{pad}" y="{pad + fr["rows"]*ch + 24}" font-family="{FONT}" font-size="13" fill="#b0b0b0">{html.escape(fr["title"])} \u00b7 fixture values illustrative</text>')
    parts.append("</svg>")
    path = OUT / f'{fr["id"]}.svg'
    path.write_text("\n".join(parts), encoding="utf-8")
    return path

def write_png(fr):
    try:
        from PIL import Image, ImageDraw, ImageFont
    except Exception as e:
        print(f"PNG skipped ({e})"); return None
    cw, ch, pad = 12, 24, 16
    font = None
    for cand in ["/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf"]:
        if os.path.exists(cand):
            font = ImageFont.truetype(cand, 19); break
    if font is None: font = ImageFont.load_default()
    img = Image.new("RGB", (fr["cols"]*cw + pad*2, fr["rows"]*ch + pad*2 + 34), (20, 20, 20))
    d = ImageDraw.Draw(img)
    d.rectangle([pad, pad, pad + fr["cols"]*cw - 1, pad + fr["rows"]*ch - 1], fill=(0, 0, 0))
    for ri, ln in enumerate(fr["lines"]):
        col = 0
        for st, t in spans_of(ln):
            if not t: continue
            hexc = COL.get(st, "#ffffff"); rgb = tuple(int(hexc[i:i+2], 16) for i in (1, 3, 5))
            if st == "inv":  # inverted cell: white fill behind black glyphs (incl. spaces)
                d.rectangle([pad + col*cw, pad + ri*ch, pad + (col+len(t))*cw - 1, pad + (ri+1)*ch - 1], fill=(255, 255, 255))
            for ch_char in t:  # per-cell draw: font advance != cell width otherwise
                if ch_char != " ":
                    d.text((pad + col*cw, pad + ri*ch + 2), ch_char, font=font, fill=rgb)
                col += 1
    d.text((pad, pad + fr["rows"]*ch + 12), f'{fr["title"]} . fixture values illustrative', font=font, fill=(176, 176, 176))
    path = OUT / f'{fr["id"]}.png'
    img.save(path)
    return path

def write_html(counter):
    cards = []
    for fr in FRAMES:
        png = counter.get(fr["id"])
        src = png.name if png else f'{fr["id"]}.svg'
        note = html.escape(fr["note"])
        cards.append(f'<figure><figcaption><strong>{html.escape(fr["title"])}</strong>'
                     f'<span>{html.escape(fr["scen"])} \u00b7 {fr["cols"]}\u00d7{fr["rows"]}</span></figcaption>'
                     f'<img src="{src}" alt="{html.escape(fr["title"])}"/>'
                     f'<p>{note}</p><p class="files">'
                     f'<a href="{fr["id"]}.txt">txt golden</a> \u00b7 <a href="{fr["id"]}.svg">svg</a>'
                     + (f' \u00b7 <a href="{fr["id"]}.png">png</a>' if png else "") + "</p></figure>")
    body = f"""<!doctype html><meta charset="utf-8"><title>Ember P4 TUI \u2014 design showcases (for approval)</title>
<style>
body{{background:#000;color:#fff;font:15px/1.5 ui-monospace,Menlo,Consolas,monospace;margin:0 auto;max-width:1280px;padding:24px}}
h1{{font-size:20px}} p.sub{{color:#b0b0b0}} figure{{border:1px solid #393939;padding:12px;margin:24px 0;background:#141414}}
figure img{{max-width:100%;height:auto;display:block}} figcaption{{display:flex;justify-content:space-between;gap:16px;flex-wrap:wrap}}
figcaption span{{color:#b0b0b0}} figure p{{color:#b0b0b0}} .files a{{color:#fff;text-decoration:underline;text-underline-offset:4px}}
table{{border-collapse:collapse}} td,th{{border:1px solid #393939;padding:4px 10px}} .sw{{display:inline-block;width:12px;height:12px;vertical-align:-1px}}
</style>
<h1>Ember P4 TUI \u2014 design showcases</h1>
<p class="sub">For Mr Freeman's approval before engineering. Source: P4 plan @ {BASE_SHA[:8]} (\u00a71 frame, \u00a73 /context, \u00a74 metrics, \u00a75 overlays, \u00a78 scenarios S1\u2013S8). All numbers are ILLUSTRATIVE FIXTURE VALUES, marked per-frame; nothing here is a product metric. Implementation is BLOCKED until approval. Detail + engineer-match values: SHOWCASES.md. Each frame also ships as exact-cell .txt (golden-test source), .svg and .png.</p>
<table><tr><th>token</th><th>value</th><th>use</th></tr>
<tr><td>bg</td><td>#000000 (freestyle --bg)</td><td>terminal</td></tr>
<tr><td>primary</td><td><span class="sw" style="background:#ffffff"></span> #ffffff (freestyle --text)</td><td>assistant text, model id, headings</td></tr>
<tr><td>muted</td><td><span class="sw" style="background:#b0b0b0"></span> #b0b0b0 (freestyle --muted)</td><td>meta, hints, tool lines, user turns</td></tr>
<tr><td>hairline / dialog</td><td>#393939 prompt hairlines; #888888 dialog border; #666666 controls</td><td>freestyle greys only — no hue anywhere (D1)</td></tr>
<tr><td>emphasis</td><td><span class="sw" style="background:#ffffff"></span> inverted cells (black on white)</td><td>overlay selection, primary action (y), ctx meter only &gt;80%</td></tr>
<tr><td>wordmark</td><td colspan="2">dotted EMBER, 5 rows, white, top-left — exact rows in txt/SHOWCASES.md (Devin placement kept)</td></tr></table>
<p class="sub">Colour audit (D1): every hex in the board/SVGs is greyscale (R=G=B); hue count = 0. Emphasis is inversion/bold/density only: S5 selected row and S3 y key are inverted; S3 border is the freestyle dialog grey; a ctx meter &gt;80% would invert its blocks. \u2713/\u2717, diff +/\u2212 and errors are white/grey. S1 shows ctx \u2591\u2591\u2591\u2591 0% from session start (D2, known limit); S3 shows esc = deny (D3). NO_COLOR: see s1-nocolor frame + SHOWCASES.md.</p>
{''.join(cards)}
<p class="sub">Ready for review \u2014 not self-approved. Next: orchestrator \u2192 Mr Freeman design approval \u2192 only then engineer card(s).</p>"""
    path = OUT / "index.html"
    path.write_text(body, encoding="utf-8")
    return path

def main():
    counter = {}
    for fr in FRAMES:
        write_txt(fr); write_svg(fr)
        counter[fr["id"]] = write_png(fr)
        print(f'{fr["id"]:28s} {fr["cols"]}x{fr["rows"]} png={"yes" if counter[fr["id"]] else "NO"}')
    p = write_html(counter)
    print("html:", p)
    pngs = [v for v in counter.values() if v]
    print(f"frames={len(FRAMES)} png={len(pngs)}/{len(FRAMES)}")
    # self-checks
    for fr in FRAMES:
        assert len(fr["lines"]) == fr["rows"]
        assert all(len(plain(ln)) <= fr["cols"] for ln in fr["lines"])
    assert TOTAL_B == 55000 and TOTAL_TOK_EST == 13750
    print("self-check PASS: every line <= cols, rows exact, S4 fixture sums 55000 B / 13750 tok est")
    print("wordmark rows:")
    for r in WORDMARK: print(repr(r))

if __name__ == "__main__":
    main()
