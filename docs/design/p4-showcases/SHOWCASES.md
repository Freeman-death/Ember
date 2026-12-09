# P4 TUI design showcases — engineer-match specification

Status: **READY FOR REVIEW — implementation blocked until Mr Freeman approves.**
Source plan: `docs/P4.md` @ `c59456df399c7d1bc252e2ed3562180dbda12ea9` (branch
`p4-tui-plan`). This folder is design only: no `src/`, `Cargo.toml`, or
`docs/P4.md` changes. Open `index.html` for the review board, or any
`<frame>.png/.svg` directly. Every frame also ships as `<frame>.txt` — exact
terminal cells, one line per row, rtrimmed — which is the golden-test source
the engineer should assert against (P4 §7 T1–T3 style).

All numbers in every frame are **illustrative fixture values** (model id,
`v0.1.0`, `42 tok/s`, `18%`, the S4 byte table, S5 prices). They exist to fix
layout and arithmetic, never as product metrics. Files are marked
"fixture values illustrative" in their captions/metadata.

## Frame index (traceability)

| Frame files | Size | P4 trace | What it proves |
|---|---|---|---|
| `s1-cold-start-120x40` | 120×40 | §1.1–1.3, §8 S1, T1 | Empty state: wordmark, title, version, workspace·model, prompt block, model-only bottom line |
| `s1-cold-start-80x24` | 80×24 | §8 S1/S7, T1/T6 | Same block at narrow; nothing clipped |
| `s1-nocolor-80x24` | 80×24 | §1.4, T9 | NO_COLOR state (see §NO_COLOR below) |
| `s2-streaming-120x40` | 120×40 | §1.3/1.5, §4, §8 S2, T2 | Collapsed ✓/✗ tool lines, hidden thinking (absent), live tok/s + ctx meter, `ctrl+c stop` |
| `s2-streaming-80x24` | 80×24 | §8 S2/S7, T2/T6 | Narrow streaming |
| `s3-approval-120x40` | 120×40 | §1.4(b), §2 `TuiApprover`, §8 S3, T4 | Orange border dialog, full args, diff underlay |
| `s3-approval-80x24` | 80×24 | §8 S3/S7, T4/T6 | Dialog fits 72 cells + 4-cell margins |
| `s4-context-120x40` | 120×40 | §3, §8 S4, T3 | Segmented bar, bytes + ≈tokens, known limit |
| `s4-context-unknown-80x24` | 80×24 | §3 unknown-limit, §8 S4/S7, T3 | `context limit unknown for this model`, no invented % |
| `s5-model-120x40` | 120×40 | §5 `/model`, §8 S5, T5 | Filter + accent-selected row |
| `s5-model-80x24` | 80×24 | §8 S5/S7, T5/T6 | Narrow picker |
| `s6-help-120x40` | 120×40 | §5 `/help`, §8 S6 | Two muted columns |
| `s6-help-80x24` | 80×24 | §8 S6/S7, T6 | Stacked columns, scrollable |
| `s8-denied-120x40` | 120×40 | §1.5, §8 S8, T4 | Denied tool, muted, turn continues |
| `s8-denied-80x24` | 80×24 | §8 S8/S7, T6 | Narrow denied state |

Sizes: P4 §8 QA captures 80×24, 120×40, 200×50. Showcases give 120×40 (wide)
+ 80×24 (narrow). At 200×50 the rule is mechanical: identical top block,
identical prompt/bottom lines, extra blank transcript rows between them,
hairlines full 200. **T1's 200×50 golden = `s1-cold-start-80x24.txt` content
with blank rows inserted above the prompt block** — no new layout decisions.

## Tokens (engineer must match)

| Token | Preview value | Terminal mapping | Used for |
|---|---|---|---|
| bg | `#000000` | ANSI black (0) | terminal background |
| primary | `#ffffff` | ANSI bright white (15) | assistant text, headings, model id, wordmark, `+` diff lines |
| muted | `#8a8a8a` | ANSI bright black / dark gray (8) — value named in P4 §1.4 | version, workspace·model, placeholder, user turns, tool lines, notices, hints, meta, `-` diff lines |
| dim | `#555555` | ANSI 8 at reduced intensity | hairlines (`─`), approval-dialog underlay text ONLY (decorative, non-text) |
| accent | `#ff8700` ember orange | xterm-256 `AnsiValue(208)` preferred; strict-16 fallback `Yellow` — **see decision D1** | ONLY §1.4 (a) overlay selection, (b) approval border + `y`, (c) ctx meter >80% |
| segment grays | `#ffffff #cccccc #a6a6a6 #8a8a8a #6e6e6e #5a5a5a` | gray ramp, no hue | S4 bar segments, paired with glyph density (below) |

Hierarchy is weight-by-color only: **white > muted gray > dim (decorative)**.
✓/✗ share the muted treatment — there is no green and no red anywhere.
Diff `+` lines are white, `−` lines muted; the sign glyph carries the meaning.

### Accent audit (visually held in every frame)
Orange appears in exactly: S3 (border + `y` key), S5 (selected row marker +
model id). No frame exceeds 80% ctx, so **no ctx meter is orange in any
frame** — that third use is specified here (meter blocks turn accent only
when pct > 80) and must be screenshot-verified by QA with an >80% fixture.
Everything else orange-adjacent (errors, denial, cursor, wordmark) is a FAIL.

## Frame contract (P4 §1, as drawn)

- **Full-bleed, col 0 start.** No global inset/padding; hairlines span the
  full terminal width. The Devin frame is edge-to-edge.
- **Prompt block never moves:** hairline, input line(s), hairline, bottom
  line are always the last 4 rows. Input grows upward ≤5 lines (§1.2),
  shrinking the transcript area; T6 resize keeps rows 21–24 intact at 80×24.
- **Exactly one bottom line.** Left cluster joined by ` · `; right hint
  flush right (last cell = last hint char), gap ≥1 space. Idle right hint =
  `/help`; streaming right hint = `ctrl+c stop` and nothing else (§1.3).
- **Absent = nothing.** A segment with no honest value renders as nothing —
  including its ` · ` separator. Never `0`, `—`, or `n/a` in the frame
  (`—` for NULLs is allowed only inside the `/usage` report, §5).
  Exceptions shown: S8 idle bottom carries `ctx ░░░░ 0%` because the fixture
  model limit is known and a turn has completed (§4 recompute point);
  cold-start S1 is model-only per T1 (see decision D2).
- **Overlays are full-screen takeovers** (S4/S5/S6): prompt block and bottom
  line are hidden; the overlay's last row is its single muted foot hint.
  `esc` returns at identical scroll offset (§3/§5).
- **Thinking hidden = absent** (S2): no placeholder line, no spinner. Buffer
  only (§1.5, `ctrl+g` toggles, T10). Waiting >2s may show the single steady
  glyph of §4 — not framed here; do not add a spinner.
- **Keyboard only.** No mouse affordances, no touch targets (terminal rows
  are the platform unit). Focus = `› ` prompt + terminal cursor, unstyled
  beyond the terminal's own cursor (accent is not a cursor color, §1.4).

## Wordmark — finalized here (P4 §10c)

Dotted block letters, U+25CF `●`, white (never accent), 5 rows, left-aligned
at col 0, 1-cell inter-letter gaps. Letters are 4 cells wide (M is 5).
Exact golden rows (internal spaces significant; each row rtrimmed):

```
●●●● ●   ● ●●●  ●●●● ●●●
●    ●● ●● ●  ● ●    ●  ●
●●●  ● ● ● ●●●  ●●●  ●●●
●    ●   ● ●  ● ●    ●●
●●●● ●   ● ●●●  ●●●● ●  ●
```

Pixel maps (for the engineer, `1` = `●`): E=`1111/1000/1110/1000/1111`,
M=`10001/11011/10101/10001/10001`, B=`1110/1001/1110/1001/1110`,
R=`1110/1001/1110/1100/1001`. Empty-state stack, rows 1–9 exactly:
rows 1–5 wordmark, row 6 blank, row 7 `Ember for Terminal` (white),
row 8 `v<VERSION>` (muted, from `CARGO_PKG_VERSION`, never hardcoded),
row 9 `<workspace basename> · <provider/model>` (muted, one line, §1.1).
No flame glyph: the dotted EMBER is the mark; at ≤5 rows a separate flame
glyph made M/B/R illegible in testing (see build notes in the run record).

## Per-scenario engineer-match values

**S1 cold start.** Bottom line = model id (white) + right `/help` (muted),
nothing between. Placeholder exactly `Ask Ember to build features, fix
bugs, or work on your code` (63 cells incl. `› `; fits 80 cols one line).

**S2 streaming.** Tool lines: `✓ <summary>` / `✗ <summary> … denied`,
muted, one line each; `+12 −3` delta suffix when known (§1.5). Bottom:
`<model> · <n> tok/s · ctx <bar> <pct>%` — model white, rest muted except
the bar glyphs+digits white while ≤80%. Ctx meter: 4 cells, filled `▓`
then `░`; filled = `clamp(round(pct/25), 0, 4)` (18% → `▓░░░`, 0% → `░░░░`);
accent only when pct > 80 (§1.4c). TPS is last-round provider-reported
only, absent while no reported tokens (§4) — the `42` here is fixture.

**S3 approval.** Dialog outer width = `cols − 8` (4-cell margins), text
width = outer − 4 (`│ ` … ` │`). Border + `y` accent; `n` muted, labels
white. Args wrapped at text width, **never truncated** (T4 half of the
contract). Diff underlay above the dialog in dim/muted. Keys as drawn:
`y` approve, `n` deny (see D3 on `esc`).

**S4 /context.** Bar: one row, 2-cell left indent, width `cols − 4`,
segment widths ∝ bytes (largest-remainder rounding, last segment absorbs
drift). Segment identity = table order + shade/glyph pairs in row order:
`█ #fff`, `▓ #ccc`, `▒ #a6a6a6`, `░ #8a8a8a`, `█ #6e6e6e`, `▓ #5a5a5a`
(glyph density still differs under NO_COLOR). Accent only if one segment
>50% of context (§3) — none in fixture. Rows: name col 34, bytes exact
right-aligned, `≈tokens` = bytes/4 labeled with `≈`, row % = share of used
bytes. Fixture arithmetic (must reconcile in T3-style tests): bytes
12,400 + 3,100 + 6,200 + 1,800 + 9,600 + 21,900 = **55,000 B**;
≈tokens 3,100+775+1,550+450+2,400+5,475 = **13,750**; shares
22.5/5.6/11.3/3.3/17.5/39.8 = 100.0%. Known-limit footer (fixture):
limit 128,000 tok provider-reported, used ≈13,750 tok est = 10.7%
(see D2/unit note). Unknown-limit: headroom row reads exactly
`context limit unknown for this model`, no %, no meter (§3).

**S5 /model.** Header `/model` white + muted key hints; filter line
`› <query>`; selected row = `› ` + model id in accent (use (a)), meta
muted; other rows model white, meta muted. Meta renders as nothing when
the provider doesn't report it (§5/PickerItem.meta). `enter` persists,
`esc` cancels unchanged (T5).

**S6 /help.** Wide: two muted columns, left col 56 cells, headings white,
entries from the §5 tables (content source is §5, layout is this frame —
full tables scroll). Narrow: columns stack, commands first screenful,
`pgup/pgdn` scrolls (T6). No orange, no selection row.

**S8 denied.** One-line muted `✗ … denied` + one muted notice
`· tool denied by approver — turn continues`; assistant text continues in
white; no error panel, no second status line, no red/orange (§1.5, T4 `n`).

## NO_COLOR (P4 §1.4, T9)

With `NO_COLOR` set: **zero fg/bg styling attributes in the rendered
buffer** — accent, muted, dim, and the S4 gray ramp all clear; glyphs,
layout, spacing identical. `s1-nocolor-80x24` therefore has the same `.txt`
as S1 narrow; its PNG/SVG are rendered monochrome to depict the state.
S4 segment identity survives NO_COLOR via glyph density (`█▓▒░`) + order.

## Decisions for approval (not silently assumed)

- **D1 — accent terminal mapping.** Preview hex `#ff8700` is xterm-256
  colour 208, but §1.4 says "16-color ANSI only". Engineer-match proposed:
  `AnsiValue(208)` where the terminal allows, else `Yellow`. If Mr Freeman
  wants strict 16-color, pick `Yellow` vs `LightRed` before M2 screenshots.
- **D2 — ctx units + session-start meter.** §4 literally divides segment
  *bytes* by the model limit; providers report limits in *tokens*. The
  showcases use ≈tokens (bytes/4, labeled) ÷ limit-tokens for the used-%,
  and share-of-used-bytes for row %. Also §1.3's "ctx 0% at session start"
  conflicts with T1's "bottom line model-only" cold-start golden; frames
  follow **T1** (model-only) and show `ctx 0%` only post-turn (S8).
  Orchestrator to reconcile both before M2/M3 tests are written.
- **D3 — approval `esc`.** P4/T4 specify `y`/`n` only. Frames show `y`/`n`.
  Recommendation: `esc` ≡ `n` (fail-closed); needs explicit say-so.

## Checks actually run (design-side)

- `python3 build_showcases.py` — regenerates all frames; asserts every
  line ≤ cols, exact row counts, S4 sums (55,000 B / 13,750 ≈tok), wordmark
  ≤5 rows. PASS (15/15 PNG+SVG+TXT).
- Visual inspection of rendered PNGs (S1, S2, S3×2, S4×2, S5, S6, S8):
  caught and fixed (a) renderer cell-advance misalignment (hairlines at
  ~80% width, displaced dialog border), (b) illegible 3-wide wordmark M/B/R,
  (c) 2-cell dialog border geometry mismatch, (d) /help heading overwriting
  the first command/shortcut. Final frames: no overflow/clipping observed.
- NOT run: no product build/test (design only, per brief); no ratatui
  TestBackend verification — that is the engineer's M2 evidence against
  these `.txt` goldens.
- Slop audit (claude-design): surface = Operate/Inspect (keyboard-driven
  terminal); score 0/10 — no gradients, no cards/panels, no hero, type is
  the terminal's own monospace by contract.

## Handoff

Branch/worktree/SHA and file list: per the kanban completion handoff
(`design/p4-showcases-t_4367b5c3`, worktree path + pushed SHA recorded
there). **Ready for orchestrator → Mr Freeman design approval. No engineer
card until approval lands; no PR (not requested), no merge, no deploy.**
