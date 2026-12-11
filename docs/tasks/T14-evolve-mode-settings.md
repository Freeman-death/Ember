# T14 — Evolve mode: per-agent settings and `/evolve` control

- **Milestone:** M5 Evolve · **Depends on:** T05 · **Blocks:** T15
- **Size:** S

## Summary

Make "the agent improves its own skills and memory" an explicit, opt-in
setting: on/off per role, overridable per run and per session with
`/evolve on|off|status`. When off, the agent pays zero tokens for it.

## Design decisions

- **D1 — Precedence:** session override > run override > role default >
  global default (`EMBER_EVOLVE_DEFAULT=off`).
- **D2 — Off means absent.** When evolve is off, memory-write and skill-edit
  tools are removed from the thread's tool list and no reflection is
  scheduled. *Rationale:* cost and context are zero, not "the model is told
  not to".
- **D3 — Levels, not just a boolean:** `off`, `memory` (facts only),
  `skills` (facts + skill edits), plus `approval: auto|review` deciding if
  changes apply immediately or wait for you (T15).
- **D4 — Session = the thread tree of a main-agent conversation or a run.**
  Stored in `thread_scopes`/`runs.settings_json`; shown in the TUI status bar
  and `/status`.

## Technical requirements

- `agent_roles.evolve` → JSON `evolve_json {level, approval, budget}`
  (migration from the boolean column in T05).
- `thread_scopes.evolve_override TEXT NULL`.
- Commands (T12 grammar): `/evolve on|off|memory|skills|status [run]`.
- Resolution function `effective_evolve(thread_id) -> EvolveSettings` used by
  tool assembly and by the T15 scheduler.

## Implementation plan

1. Settings model + resolution + migration.
2. Tool list filtering by effective level.
3. Commands in TUI and channels; status display.

## Acceptance tests

- Role default on, `/evolve off` in session → `remember` tool absent, no
  reflection event scheduled at session end.
- Run override beats role default; session override beats run.
