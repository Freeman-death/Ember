# T00d — PR #16 closeout (D0–D5)

Status: **Done** (execution evidence is recorded on PR #16;
landed via the D5-DROP canonical history replacement).

> Provenance: no separate T00d card file was found in this repo or
> in the project vault when the cards were copied into
> `docs/tasks/` (2026-12-11). This stub records the delivered
> scope from the D0–D5 closeout instructions and the commit
> history rather than reproducing a source card.

## Scope delivered

- D0 owner decision: **DROP** the `39ccf8e` merge of old `main`
  history; D-DROP-1 removed it from `development` after proving
  tree-identity with `5d4f3f5` and pushing the
  `archive/development-with-main-merge` backup tag
- D1 TUI screenshot suite: tmux/Pillow dependencies verified,
  `ci.sh --full` run on `development`, all 24 screenshots (S1–S8 ×
  3 sizes) compared against goldens regenerated at the pre-T00
  commit `c1fe52b`; `ci.sh --full` now fails hard without tmux
  (only `EMBER_ALLOW_SKIP_TUI=1` skips, with a warning banner);
  results recorded in `docs/QUALITY.md`
- D2 `detach_at_dir` owns a private CLOEXEC duplicate of the cwd
  `Dir` (moved into the `pre_exec` closure), so dropping the
  caller's handle before `spawn()` cannot redirect the child;
  `detach_at_dir_survives_handle_drop` test added
- D3 housekeeping: "T00 complete" summary in `docs/QUALITY.md`,
  README status points at `docs/tasks/00-INDEX.md` and the
  `development` branch, task cards copied into `docs/tasks/`
- D4 PR #15 closed as superseded by PR #16
- D5-DROP: `main` replaced by the rewritten `development` history
  under `--force-with-lease` after the
  `archive/main-pre-rewrite` backup tag; `main` == `development`

## Definition of done

See the Definition of done in the D0–D5 instructions; evidence
(command output) is pasted on PR #16 per item.
