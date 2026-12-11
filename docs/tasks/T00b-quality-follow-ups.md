# T00b — Quality follow-ups (B1–B6, A2–A4)

Status: **Done** (landed through PR #16 / the D5 canonical history
replacement; measured scorecard in [docs/QUALITY.md](../QUALITY.md)).

> Provenance: no separate T00b card file was found in this repo or
> in the project vault when the cards were copied into
> `docs/tasks/` (2026-12-11). This stub records the delivered
> scope from `docs/QUALITY.md` and the commit history rather than
> reproducing a source card.

## Scope delivered

- B1 Q5 splits (pure moves): `main.rs` → `cli/`, `agent.rs`,
  `provider/`, `tui/app` → `app/{clock,types,overlay,update,keys,submit}`,
  `ingress` serve machinery → `ingress_serve.rs`, `workflow` errors
  → `workflow/errors.rs`
- B2 ingress hardening / formatting on the split tree
- B3 cap-std confinement: file-tool I/O through the workspace root
  `cap_std::fs::Dir` handle
- B4 typed errors: per-module error types; `SessionError` typed enum
  replacing `Box<dyn Error>` in the agent session/children APIs
  (`Box<dyn Error>` remains only at upstream-trait boundaries)
- B5 lint + coverage: `clippy::needless_pass_by_value` denied with
  0 allowed exceptions; fault-injection coverage tests
  (default-features tests 231 → 256 at B5)
- B6 migrations guardrail: conditional `ADD COLUMN` allowlisted to
  schema version 3
- A2 `drive_until_quiet` drains a child report closed inside the turn
- A3 child-env allowlist documented and proven; the per-workflow
  `env_allow` requirement is carried by T04
- A4 workflow test commands get a timeout with process-group kill
  and failed evidence recorded

## Definition of done

Met on `development`: B5 scorecard and coverage measurements are
recorded verbatim in `docs/QUALITY.md`; post-B5 residual closure
was tracked as T00c.
