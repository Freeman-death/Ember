# P4 TUI design showcases — engineer-match specification (r3)

Status: **READY FOR REVIEW (r3) — implementation blocked until Mr Freeman approves.**
Source plan: `docs/P4.md` @ `c59456df399c7d1bc252e2ed3562180dbda12ea9` (branch
`p4-tui-plan`). This folder is design only: no `src/`, `Cargo.toml`, or
`docs/P4.md` changes. Open `index.html` for the review board, or any
`<frame>.png/.svg` directly. Every frame also ships as `<frame>.txt` — exact
terminal cells, one line per row, rtrimmed — which is the golden-test source
the engineer should assert against (P4 §7 T1–T3 style).

All numbers in every frame are illustrative fixture values (model id,
`42 tok/s`, `18%`, the S4 byte table, S5 prices). They exist to fix layout and
arithmetic, never as product metrics. Rendered frames contain only terminal
UI — no caption/annotation strip is drawn in any PNG/SVG/txt frame (board
headings in `index.html`, outside the frames, remain).

History (one line): r1 carried a single-hue accent spec; r2 (D1–D3 below)
removed all hue and adopted the Devin frame; r3 (changes below) supersedes
the r2 wordmark/title/hint/input treatments — do not resurrect them from
P4 §1.4/§10(a) or from r2.

## r3 changes (Mr Freeman round 3 — applied to ALL frames)

1. Input prompt is the glyph plus empty input only (`› `), nothing after it.
2. The mark is ASCII-art lettering spelling EMBER (exact golden below),
   top-left, small, monochrome. Nothing under the logo.
3. Title line under the mark: removed.
4. Version line: removed.
5. Muted workspace·model context line under the mark: removed — nothing
   under the logo.
6. Bottom-line right-side command hint: removed. The bottom line keeps only
   its left cluster (model + ctx meter where applicable); right side empty.
7. Fixture caption strip/text: removed from rendered frames. Frames contain
   only terminal UI, no annotations. (Board headings outside frames in
   `index.html` are fine.)

## Owner decisions (2026-12-09) — contract overrides, still binding in r3

- **D1 — strictly monochrome (freestyle governs palette only).** Freestyle
  skill is authoritative for colour: black/white/grey, no hue anywhere.
  **This OVERRIDES P4 §1.4's hue accent and §10(a).** Emphasis = inversion,
  bold, underline, block density — never colour. Dialog border = freestyle
  dialog grey `#888888`; overlay selection and primary `y` key = inverted
  cells; ctx meter >80% = inverted/bold blocks, not a hue.
- **D2 — ctx meter from session start.** Known limit ⇒ `ctx ░░░░ 0%` from
  session start (S1). Unknown limit ⇒ meter segment renders as nothing and
  `/context` shows the unknown-limit line (S4-unknown). ≈tokens = bytes ÷ 4,
  labelled `≈` in `/context`.
- **D3 — approval `esc` = deny.** In the approval dialog `esc` denies,
  fail-closed (in-frame: `esc deny — fail-closed`). `y` approves, `n` denies.

## Layout authority — the Devin frame

Faithful Devin-for-Terminal frame (P4 §1): black terminal, small ASCII EMBER
logo top-left with nothing under it, transcript area otherwise empty in S1,
a single prompt line bracketed by two full-width hairlines, and exactly one
bottom line (left cluster only; right side empty in r3). Nothing else
persistent. Freestyle governs only palette discipline inside that frame.

## Frame index (traceability)

| Frame files | Size | P4 trace | What it proves |
|---|---|---|---|
| `s1-cold-start-120x40` | 120×40 | §1.1–1.3, §8 S1, T1 | Empty state: ASCII logo only, prompt glyph+empty input, bottom = model + `ctx ░░░░ 0%` (D2) |
| `s1-cold-start-80x24` | 80×24 | §8 S1/S7, T1/T6 | Same at narrow; nothing clipped |
| `s1-nocolor-80x24` | 80×24 | §1.4, T9 | NO_COLOR state (see below) |
| `s2-streaming-120x40` | 120×40 | §1.3/1.5, §4, §8 S2, T2 | Collapsed ✓/✗ tool lines, hidden thinking (absent), live tok/s + ctx meter; bottom right empty |
| `s2-streaming-80x24` | 80×24 | §8 S2/S7, T2/T6 | Narrow streaming |
| `s3-approval-120x40` | 120×40 | §2 `TuiApprover`, §8 S3, T4 | Dialog-grey border, inverted `y`, `esc` deny fail-closed (D3), full args, diff above |
| `s3-approval-80x24` | 80×24 | §8 S3/S7, T4/T6 | Dialog fits 72 cells + 4-cell margins |
| `s4-context-120x40` | 120×40 | §3, §8 S4, T3 | Segmented bar, bytes + ≈tokens, known limit |
| `s4-context-unknown-80x24` | 80×24 | §3 unknown-limit, §8 S4/S7, T3 | `context limit unknown for this model`, no invented % |
| `s5-model-120x40` | 120×40 | §5 `/model`, §8 S5, T5 | Filter + inverted selected row |
| `s5-model-80x24` | 80×24 | §8 S5/S7, T5/T6 | Narrow picker |
| `s6-help-120x40` | 120×40 | §5 `/help`, §8 S6 | Two muted columns (overlay content, real UI) |
| `s6-help-80x24` | 80×24 | §8 S6/S7, T6 | Stacked columns, scrollable |
| `s8-denied-120x40` | 120×40 | §1.5, §8 S8, T4 | Denied tool, muted, turn continues; `ctx ░░░░ 0%` (D2); bottom right empty |
| `s8-denied-80x24` | 80×24 | §8 S8/S7, T6 | Narrow denied state |

Sizes: 120×40 (wide) + 80×24 (narrow). At larger sizes the rule is mechanical:
identical logo-only top block, identical prompt/bottom lines, extra blank
transcript rows between them, hairlines full width.

## Tokens — freestyle → terminal mapping (engineer must match)

Every preview hex is greyscale (R=G=B). In real terminal cells use the
nearest greyscale ANSI style named, or exact greyscale truecolour where
supported — provided R=G=B. **No cell may carry a hue.**

| Freestyle token | Preview hex | Terminal cell mapping | Used for |
|---|---|---|---|
| `--bg` | `#000000` | background black | terminal background |
| `--text` | `#ffffff` | fg bright white (bold for headings/model id) | assistant text, headings, model id, logo, `+` diff lines |
| `--muted` | `#b0b0b0` | fg grey at normal intensity | workspace-free meta, user turns, tool lines, notices, hints in overlays, `−` diff lines |
| `--border` | `#393939` | fg dim dark grey | prompt hairlines (`─`), full width |
| `--subtle` | `#141414` | background subtle fill (board/SVG surround only) | preview surround; not a text style |
| control border | `#666666` | fg mid grey | controls |
| dialog border | `#888888` | fg grey | S3 approval-dialog border |
| disabled | `#808080` / `#999999` | fg grey dim | diff underlay only |
| segment greys | `#ffffff #cccccc #b0b0b0 #8a8a8a #666666 #4a4a4a` | grey ramp + glyph density | S4 bar segments |
| inversion | `#ffffff` fill / `#000000` glyph | reversed cell | overlay selection, primary `y`, ctx>80% blocks |

Hierarchy: **white (bold) > muted grey > disabled grey (decorative only).**
✓/✗ share the muted treatment. Diff `+` white, `−` muted; sign glyph carries
meaning. Emphasis is never a colour change.

### Colour audit (holds in every frame)

Zero non-greyscale hex and zero hue-named ANSI values in any `.svg`, board
CSS, `.txt`, or builder token. Proof (grep counts) is in the kanban handoff.

## Frame contract (P4 §1, as drawn in r3)

- **Full-bleed, col 0 start.** Hairlines span full terminal width.
- **Prompt block never moves:** hairline, input line(s), hairline, bottom
  line are always the last 4 rows. Idle input line is exactly `› ` (glyph +
  empty input; in rtrimmed `.txt` goldens it appears as `›`).
- **Exactly one bottom line, left cluster only.** Left cluster joined by
  ` · `; right side empty in r3 (no right-side hint on any frame's bottom
  line). Streaming bottom likewise ends at the ctx meter.
- **Absent = nothing**, with D2 exception: no honest value ⇒ render nothing,
  including its separator. S1/S8 carry `ctx ░░░░ 0%` because the fixture
  limit is known (D2). Unknown limit ⇒ whole ctx segment renders nothing.
  TPS renders as nothing while no reported tokens exist.
- **Overlays are full-screen takeovers** (S4/S5/S6): prompt block and bottom
  line hidden; overlay's last row is its single muted foot hint (real overlay
  UI, e.g. `esc close`). `esc` returns at identical scroll offset.
- **Thinking hidden = absent** (S2): no line, no spinner. Buffer only.
- **Keyboard only.** Focus = `› ` prompt + terminal cursor.

## Logo — ASCII-art EMBER AGENT

White on black, top-left at column 0. Use plain `EMBER AGENT` when the six-row drawing cannot fit.

```
 ______ __  __  ____   ______ _____               _____ ______ _   _ _______
|  ____|  \/  ||  _ \ |  ____|  __ \        /\   / ____|  ____| \ | |__   __|
| |__  | \  / || |_) || |__  | |__) |      /  \ | |  __| |__  |  \| |  | |
|  __| | |\/| ||  _ < |  __| |  _  /      / /\ \| | |_ |  __| | . ` |  | |
| |____| |  | || |_) || |____| | \ \     / ____ \ |__| | |____| |\  |  | |
|______|_|  |_||____/ |______|_|  \_\   /_/    \_\_____|______|_| \_|  |_|
```

## Per-scenario engineer-match values

**S1 cold start.** Logo rows 1–6 only (above); transcript otherwise empty.
Prompt: `› ` + empty input. Bottom (D2): model id (white) +
` · ctx ░░░░ 0%` (bar white, label/digits muted); right side empty.

**S2 streaming.** Tool lines muted, one line each. Bottom:
`<model> · <n> tok/s · ctx <bar> <pct>%`, right side empty. Ctx meter:
4 cells, filled `▓` then `░`; >80% inverts/boldens (D1). TPS fixture `42`.

**S3 approval.** Dialog outer width = `cols − 8`, text width = outer − 4.
Border `#888888` (D1); `y` inverted, `n` muted, labels white. In-frame rows:
`esc deny — fail-closed` and key row `y approve / n deny / esc deny`.
Args wrapped, never truncated. Diff above dialog. Prompt glyph+empty input.

**S4 /context.** Bar: one row, 2-cell indent, width `cols − 4`, widths ∝
bytes (last segment absorbs drift). Segment identity = order + shade/glyph:
`█ #fff`, `▓ #ccc`, `▒ #b0b0b0`, `░ #8a8a8a`, `█ #666`, `▓ #4a4a4a`.
Fixture: bytes sum **55,000 B**; ≈tokens **13,750**; shares
22.5/5.6/11.3/3.3/17.5/39.8 = 100.0%. Known limit 128,000 tok, used ≈10.7%.
Unknown-limit headroom reads exactly
`context limit unknown for this model`, no %, no meter.

**S5 /model.** Header white + muted key hints; filter line `› <query>`;
selected row = inverted `› ` + model id; meta muted after inverted span;
absent meta renders as nothing. `enter` persists, `esc` cancels unchanged.

**S6 /help.** Wide: two muted columns, left col 56 cells, headings white.
Narrow: columns stack, scrollable. (`/help` here is overlay content — real
UI — not a bottom-line hint.)

**S8 denied.** One muted `✗ … denied` + one muted notice; assistant text
continues in white; no error panel. Prompt glyph+empty input; bottom
`ctx ░░░░ 0%` (D2), right side empty.

## NO_COLOR (P4 §1.4, T9)

With `NO_COLOR` set: zero fg/bg styling attributes in the rendered buffer —
glyphs/layout identical. `s1-nocolor-80x24.txt` therefore equals S1 narrow
`.txt`. S4 segment identity survives via glyph density (`█▓▒░`) + order.

## Decisions (recorded 2026-12-09, no longer open)

- **D1 — monochrome.** §1.4 hue accent overridden. Greyscale ANSI / reversed
  cells per token table; exact greys govern previews. No hue value.
- **D2 — ctx units + session-start meter.** ≈tokens (bytes/4) ÷ limit.
  Known limit ⇒ `ctx ░░░░ 0%` from session start; unknown ⇒ meter hidden.
- **D3 — approval `esc` = deny** (fail-closed), in S3 frame.
- **R3 — frame stripping.** ASCII logo only at top-left; no title/version/
  context line; prompt glyph+empty input; bottom line left-cluster only;
  no caption/annotation inside any rendered frame.

## Checks actually run (design-side, r3)

- `python3 build_showcases.py` — PASS 15/15 (txt+SVG+PNG+board); asserts
  every line ≤ cols, exact rows, S4 sums (55,000 B / 13,750 ≈tok), logo
  rows printed and matched to the golden above.
- Txt-golden audits (counts in kanban handoff): input hint text 0; title
  line 0; version line 0; bottom-line right-side command hint 0 (command
  name appears only inside the S6 `/help` overlay frame, real UI);
  caption annotation string 0 in frames.
- Colour audit: every hex in SVG/board/builder is greyscale (R=G=B) —
  scripted check, count in handoff.
- Visual inspection of every PNG (all 15, 120×40 + 80×24): no clipping;
  logo-only top-left in S1, hairline-bracketed empty prompt, single bottom
  line with empty right side, closed S3 dialog border, inverted `y`.
- NOT run: no product build/test (design only); no ratatui TestBackend
  verification — engineer's evidence after approval.

## Handoff

Branch/worktree/SHA: per kanban completion handoff for t_71f20be7.
**Ready for orchestrator → Mr Freeman design approval. No engineer card
until approval lands; no PR (not requested), no merge, no deploy.**

### v0.3.0 brand review

S2 shows an answer already streaming. The waiting indicator disappears
on first content, so S2 keeps its one-line metrics and hidden reasoning.
S3 prefixes the tool question with ▲ (ASCII ^). The target stays on the
next line, with full arguments and the deny controls still visible.
