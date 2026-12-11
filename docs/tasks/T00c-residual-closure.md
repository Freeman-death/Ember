# T00c — Post-B5 residual closure

Status: **Done** (landed through PR #16 / the D5 canonical history
replacement; measured scorecard in [docs/QUALITY.md](../QUALITY.md)).

> Provenance: no separate T00c card file was found in this repo or
> in the project vault when the cards were copied into
> `docs/tasks/` (2026-12-11). This stub records the delivered
> scope from `docs/QUALITY.md` and the commit history rather than
> reproducing a source card.

## Scope delivered

- The 8 non-frozen B5 functions-over-80-lines exceptions extracted
  into named helpers (store recall/append, picker frame/key
  handling, ingress serve loop, `ember-ingress` main, tool
  `execute` bodies, `do_shell`); 4 frozen-feature exceptions remain
- `workflow/mod.rs` >800-line residual closed by the pure-move
  split of `WorkflowError` to `workflow/errors.rs`
- Shell cwd confinement: the child `fchdir`s to the already-open
  cap-std cwd handle in `pre_exec`
  (`sys::process::detach_at_dir`), with the deterministic
  `shell_cwd_after_resolve_symlink_swap_cannot_escape` test;
  non-unix keeps the resolved display path (documented residual)
- `SessionError` typed enum in the agent session/children APIs
- Follow-up clippy fixes after the splits; `docs/QUALITY.md`
  residual closure (functions/files/shell-cwd/SessionError)

## Definition of done

Met on `development`: only frozen-feature files exceed 800 lines
(raw) and only frozen-feature functions exceed 80 lines, measured
in `docs/QUALITY.md`. Closeout of the remaining review items
(screenshots, fd ownership, housekeeping, merge) is T00d.
