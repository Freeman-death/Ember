# P4 TUI design showcases — engineer-match specification (r2)

Status: **READY FOR REVIEW (r2) — implementation blocked until Mr Freeman approves.**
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

History (one line): r1 @ `08657ca3` carried a single-hue accent spec; r2 removes
it entirely per D1 below — do not resurrect it from P4 §1.4/§10(a).

## Owner decisions (2026-12-09) — contract overrides

- **D1 — strictly monochrome (freestyle governs palette only).** Freestyle
  skill (`/opt/data/profiles/web/skills/design/freestyle/SKILL.md`) is
  authoritative for colour: black/white/grey, no hue anywhere. **This
  OVERRIDES P4 §1.4's hue accent and §10(a) — the engineer/QA must not apply
  §1.4 literally.** Emphasis in the TUI = inversion (white-on-black ↔
  black-on-white reversed cells), bold, underline, and block density — never
  colour. Approval-dialog border = freestyle dialog grey `#888888`; overlay
  selection and the primary `y` key = inverted cells; ctx meter >80% =
  inverted/bold blocks, not a hue.
- **D2 — ctx meter from session start.** When the model context limit is
  known, the meter shows `ctx ░░░░ 0%` from session start (S1 frames). When
  the limit is unknown, the meter segment renders as nothing and `/context`
  shows the unknown-limit line (S4-unknown). Units: bytes ÷ 4 = ≈tokens,
  labelled `≈` in `/context`.
- **D3 — approval `esc` = deny.** In the approval dialog `esc` denies,
  fail-closed (annotated in the S3 frame: `esc deny — fail-closed (D3)`).
  `y` approves, `n` denies.

## Layout authority — the Devin frame

Primary target is a faithful clone of the Devin-for-Terminal frame (P4 §1
reference): black terminal, small dotted wordmark block top-left with product
name + version beneath it and exactly one muted workspace·model line,
transcript area otherwise empty, a single prompt line bracketed by two
full-width hairlines, and exactly one bottom line (model left, single hint
right). Nothing else persistent. **Devin-frame proportions are the acceptance
yardstick.** Freestyle governs only the palette discipline inside that frame;
where a freestyle component pattern would clash with the Devin frame, the
Devin frame wins. The wordmark is unchanged from r1 (see Wordmark) unless
freestyle gave a reason to change it — it gives none: the dotted block is
already white-on-black, top-left, small, and paired with the name/version
beneath it exactly as in the reference.

## Frame index (traceability)

| Frame files | Size | P4 trace | What it proves |
|---|---|---|---|
| `s1-cold-start-120x40` | 120×40 | §1.1–1.3, §8 S1, T1 | Devin empty state: wordmark, title, version, one muted workspace·model line, prompt block, bottom = model + `ctx ░░░░ 0%` (D2, known limit) + `/help` |
| `s1-cold-start-80x24` | 80×24 | §8 S1/S7, T1/T6 | Same Devin block at narrow; nothing clipped |
| `s1-nocolor-80x24` | 80×24 | §1.4, T9 | NO_COLOR state (see §NO_COLOR below) |
| `s2-streaming-120x40` | 120×40 | §1.3/1.5, §4, §8 S2, T2 | Collapsed ✓/✗ tool lines, hidden thinking (absent), live tok/s + ctx meter, `ctrl+c stop` |
| `s2-streaming-80x24` | 80×24 | §8 S2/S7, T2/T6 | Narrow streaming |
| `s3-approval-120x40` | 120×40 | §2 `TuiApprover`, §8 S3, T4 | Dialog-grey border, inverted `y`, `esc` = deny annotated (D3), full args, diff underlay |
| `s3-approval-80x24` | 80×24 | §8 S3/S7, T4/T6 | Dialog fits 72 cells + 4-cell margins |
| `s4-context-120x40` | 120×40 | §3, §8 S4, T3 | Segmented bar, bytes + ≈tokens, known limit |
| `s4-context-unknown-80x24` | 80×24 | §3 unknown-limit, §8 S4/S7, T3 | `context limit unknown for this model`, no invented % |
| `s5-model-120x40` | 120×40 | §5 `/model`, §8 S5, T5 | Filter + inverted selected row |
| `s5-model-80x24` | 80×24 | §8 S5/S7, T5/T6 | Narrow picker |
| `s6-help-120x40` | 120×40 | §5 `/help`, §8 S6 | Two muted columns |
| `s6-help-80x24` | 80×24 | §8 S6/S7, T6 | Stacked columns, scrollable |
| `s8-denied-120x40` | 120×40 | §1.5, §8 S8, T4 | Denied tool, muted, turn continues; `ctx ░░░░ 0%` (D2) |
| `s8-denied-80x24` | 80×24 | §8 S8/S7, T6 | Narrow denied state |

Sizes: P4 §8 QA captures 80×24, 120×40, 200×50. Showcases give 120×40 (wide)
+ 80×24 (narrow). At 200×50 the rule is mechanical: identical top block,
identical prompt/bottom lines, extra blank transcript rows between them,
hairlines full 200.

## Tokens — freestyle → terminal mapping (engineer must match)

Preview hexes below are exact in the SVG/PNG/board (every hex is greyscale,
R=G=B). In real terminal cells use the nearest greyscale ANSI style named in
the mapping column, or an exact greyscale truecolour value where the terminal
supports it — provided R=G=B. **No cell may carry a hue.**

| Freestyle token | Preview hex | Terminal cell mapping | Used for |
|---|---|---|---|
| `--bg` | `#000000` | background black; no fg attribute | terminal/panel background |
| `--text` | `#ffffff` | fg bright white (bold for headings/model id) | assistant text, headings, model id, wordmark, `+` diff lines |
| `--muted` | `#b0b0b0` | fg white/grey at normal intensity (bright-black equivalent on 16-colour palettes) | version, workspace·model, placeholder, user turns, tool lines, notices, hints, meta, `−` diff lines |
| `--border` | `#393939` | fg dim dark grey | prompt hairlines (`─`), full terminal width |
| `--subtle` | `#141414` | background subtle fill (board/SVG surround only) | preview surround; not a text style |
| control border | `#666666` | fg mid grey | controls where a stronger-than-hairline edge is drawn |
| dialog border | `#888888` | fg grey (normal intensity) | S3 approval-dialog border |
| disabled | `#808080` / `#999999` | fg grey dim | diff underlay only (decorative, non-text) |
| segment greys | `#ffffff #cccccc #b0b0b0 #8a8a8a #666666 #4a4a4a` | grey ramp paired with glyph density | S4 bar segments |
| inversion | `#ffffff` fill / `#000000` glyph | reversed cell (swap fg/bg) | overlay selection, primary action (`y`), ctx>80% blocks, >50% S4 segment |

Hierarchy: **white (bold) > muted grey > disabled grey (decorative only)**.
✓/✗ share the muted treatment. Diff `+` lines are white, `−` lines muted;
the sign glyph carries the meaning. Emphasis is never a colour change:
selection/focus/primary action invert; >80% ctx inverts/boldens its blocks.

### Colour audit (holds in every frame)

Zero non-greyscale hex and zero hue-named ANSI values in any `.svg`, board
CSS, `.txt`, or builder token. The r1 hue hex count is 0
by grep (proof in the kanban handoff). Errors, denial, cursor, and wordmark
carry no hue either — a FAIL if any appears.

## Frame contract (P4 §1, as drawn)

- **Full-bleed, col 0 start.** No global inset/padding; hairlines span the
  full terminal width. The Devin frame is edge-to-edge.
- **Prompt block never moves:** hairline, input line(s), hairline, bottom
  line are always the last 4 rows. Input grows upward ≤5 lines (§1.2),
  shrinking the transcript area; T6 resize keeps rows 21–24 intact at 80×24.
- **Exactly one bottom line.** Left cluster joined by ` · `; right hint
  flush right (last cell = last hint char), gap ≥1 space. Idle right hint =
  `/help`; streaming right hint = `ctrl+c stop` and nothing else (§1.3).
- **Absent = nothing**, with the D2 exception: a segment with no honest
  value renders as nothing — including its ` · ` separator. Never `0`,
  `—`, or `n/a` in the frame (`—` for NULLs is allowed only inside the
  `/usage` report, §5). Exceptions shown: S1/S8 idle bottom carries
  `ctx ░░░░ 0%` because the fixture model limit is known (D2 — from session
  start, not only post-turn); if the limit were unknown the whole ctx
  segment would render as nothing. TPS still renders as nothing while no
  reported tokens exist (§4).
- **Overlays are full-screen takeovers** (S4/S5/S6): prompt block and bottom
  line are hidden; the overlay's last row is its single muted foot hint.
  `esc` returns at identical scroll offset (§3/§5).
- **Thinking hidden = absent** (S2): no placeholder line, no spinner. Buffer
  only (§1.5, `ctrl+g` toggles, T10). Waiting >2s may show the single steady
  glyph of §4 — not framed here; do not add a spinner.
- **Keyboard only.** No mouse affordances, no touch targets (terminal rows
  are the platform unit). Focus = `› ` prompt + terminal cursor, unstyled
  beyond the terminal's own cursor.

## Wordmark — finalized here (P4 §10c), unchanged in r2

Dotted block letters, U+25CF `●`, white (never a hue), 5 rows, left-aligned
at col 0, 1-cell inter-letter gaps — matching the Devin reference's small
dotted-block style/size/placement. Letters are 4 cells wide (M is 5).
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
Rationale for keeping it in r2: freestyle has no wordmark rule and the
Devin reference is itself a small dotted block with name+version beneath —
the retained mark already matches both authorities, so changing it would
add churn without a contract basis.

## Per-scenario engineer-match values

**S1 cold start.** Devin empty state (rows 1–9 above; transcript otherwise
empty). Bottom line (D2, known limit): model id (white) + ` · ctx ░░░░ 0%`
(bar white, label/digits muted) + right `/help` (muted). Placeholder exactly
`Ask Ember to build features, fix bugs, or work on your code` (63 cells incl.
`› `; fits 80 cols one line).

**S2 streaming.** Tool lines: `✓ <summary>` / `✗ <summary> … denied`,
muted, one line each; `+12 −3` delta suffix when known (§1.5). Bottom:
`<model> · <n> tok/s · ctx <bar> <pct>%` — model white, rest muted except
the bar glyphs+digits white while ≤80%. Ctx meter: 4 cells, filled `▓`
then `░`; filled = `clamp(round(pct/25), 0, 4)` (18% → `▓░░░`, 0% → `░░░░`);
when pct > 80 the bar blocks invert/bolden (D1) — no frame here exceeds 80%,
so no meter is inverted in these fixtures; QA must screenshot-verify with an
>80% fixture. TPS is last-round provider-reported only, absent while no
reported tokens (§4) — the `42` here is fixture.

**S3 approval.** Dialog outer width = `cols − 8` (4-cell margins), text
width = outer − 4 (`│ ` … ` │`). Border in dialog grey `#888888` (D1);
`y` inverted (primary action), `n` muted, labels white. In-frame annotation:
`esc deny — fail-closed (D3)`, and the key row reads `y approve / n deny /
esc deny`. Args wrapped at text width, **never truncated** (T4 half of the
contract). Diff underlay above the dialog in disabled grey. Keys: `y`
approve, `n` deny, `esc` deny (D3).

**S4 /context.** Bar: one row, 2-cell left indent, width `cols − 4`,
segment widths ∝ bytes (largest-remainder rounding, last segment absorbs
drift). Segment identity = table order + shade/glyph pairs in row order:
`█ #fff`, `▓ #ccc`, `▒ #b0b0b0`, `░ #8a8a8a`, `█ #666`, `▓ #4a4a4a`
(glyph density still differs under NO_COLOR). If one segment >50% of
context (§3) its blocks invert (D1) — none in fixture. Rows: name col 34,
bytes exact right-aligned, `≈tokens` = bytes/4 labelled with `≈` (D2),
row % = share of used bytes. Fixture arithmetic (must reconcile in
T3-style tests): bytes 12,400 + 3,100 + 6,200 + 1,800 + 9,600 + 21,900 =
**55,000 B**; ≈tokens 3,100+775+1,550+450+2,400+5,475 = **13,750**; shares
22.5/5.6/11.3/3.3/17.5/39.8 = 100.0%. Known-limit footer (fixture):
limit 128,000 tok provider-reported, used ≈13,750 tok est = 10.7%.
Unknown-limit: headroom row reads exactly
`context limit unknown for this model`, no %, no meter (§3/D2).

**S5 /model.** Header `/model` white + muted key hints; filter line
`› <query>`; selected row = inverted `› ` + model id (black on white, D1),
meta muted immediately after the inverted span; other rows model white,
meta muted. Meta renders as nothing when the provider doesn't report it
(§5/PickerItem.meta). `enter` persists, `esc` cancels unchanged (T5).

**S6 /help.** Wide: two muted columns, left col 56 cells, headings white,
entries from the §5 tables (content source is §5, layout is this frame —
full tables scroll). Narrow: columns stack, commands first screenful,
`pgup/pgdn` scrolls (T6). No selection row, no hue.

**S8 denied.** One-line muted `✗ … denied` + one muted notice
`· tool denied by approver — turn continues`; assistant text continues in
white; no error panel, no second status line, no hue (§1.5, T4 `n`).
Bottom carries `ctx ░░░░ 0%` (D2, known-limit fixture).

## NO_COLOR (P4 §1.4, T9)

With `NO_COLOR` set: **zero fg/bg styling attributes in the rendered
buffer** — muted, dim, segment greys, and inversion all clear; glyphs,
layout, spacing identical. `s1-nocolor-80x24` therefore has the same `.txt`
as S1 narrow; its PNG/SVG are rendered monochrome to depict the state.
S4 segment identity survives NO_COLOR via glyph density (`█▓▒░`) + order.

## Decisions (recorded 2026-12-09, no longer open)

- **D1 — monochrome.** Freestyle palette only; §1.4 hue accent overridden
  (see header). Terminal mapping: greyscale ANSI styles / reversed cells
  per the token table; exact `#000/#fff/#b0b0b0/#393939/#141414/#666/#888`
  greys govern previews. No hue value of any kind.
- **D2 — ctx units + session-start meter.** ≈tokens (bytes/4, labelled
  `≈`) ÷ limit-tokens for used-%; share-of-used-bytes for row %. Known
  limit ⇒ `ctx ░░░░ 0%` from session start (S1); unknown limit ⇒ meter
  hidden everywhere, unknown-limit line in `/context`.
- **D3 — approval `esc` = deny** (fail-closed), annotated in S3.

## Checks actually run (design-side, r2)

- `python3 build_showcases.py` — regenerates all frames; asserts every
  line ≤ cols, exact row counts, S4 sums (55,000 B / 13,750 ≈tok), wordmark
  ≤5 rows. PASS (15/15 PNG+SVG+TXT) — rerun evidence in the run record.
- Colour audit: scripted grep over all `.svg`/`index.html`/builder hexes
  asserting every hex is greyscale (R=G=B) and the r1 hue hex count = 0;
  counts reported in the kanban handoff.
- Visual inspection of every rendered PNG (all 15, at 120×40 and 80×24):
  no clipping/overflow; Devin-frame proportions held (wordmark top-left,
  one prompt line between hairlines, one bottom line); inverted cells
  render black-on-white in S3 (`y`) and S5 (selected row).
- NOT run: no product build/test (design only, per brief); no ratatui
  TestBackend verification — that is the engineer's evidence against
  these `.txt` goldens after approval.
- Slop audit (claude-design): surface = Operate/Inspect (keyboard-driven
  terminal); score 0/10 — no gradients, no cards/panels in-frame, no hero,
  type is the terminal's own monospace by contract.

## Handoff

Branch/worktree/SHA and file list: per the kanban completion handoff
(`design/p4-showcases-t_4367b5c3`, worktree path + pushed SHA recorded
there). **Ready for orchestrator → Mr Freeman design approval. No engineer
card until approval lands; no PR (not requested), no merge, no deploy.**
