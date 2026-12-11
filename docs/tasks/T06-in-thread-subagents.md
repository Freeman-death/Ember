# T06 — In-thread subagents: cheap model + scoped writes

- **Milestone:** M2 Agents · **Depends on:** T05 · **Blocks:** —
- **Size:** M

## Summary

Make subagents the default way any agent (main or workflow agent) offloads
small tasks — "find where X is defined", "summarise this log", "update these
3 imports" — using a **cheaper model** and a **narrower tool scope**, so the
parent keeps a small context and a low bill. Subagents remain in-thread
helpers; they never become workflow steps.

## Context (today)

- Upstream `spawn_thread` with `fresh_context`; Ember adds depth/concurrency
  caps (`src/store.rs:2209-2225`, defaults depth 1, max 4), per-worker
  budgets, supervisor, `stop_child`, restart reconciliation.
- Workers are read-only by construction (`worker_tools` in
  `src/tools/local.rs:715`) and use the same model as the root.

## Scope

Per-subagent model, tool profiles (read-only / scoped-write / custom), scope
inheritance rules, prompt guidance, cost reporting.

## Design decisions

- **D1 — Model resolution for subagents:** `spawn_thread` args may include
  `profile`; model = profile model → parent role's `subagent_model` → global
  `EMBER_SUBAGENT_MODEL` → parent model. Stored in
  `thread_scopes.model_override`.
- **D2 — Tool profiles, not free lists.** Profiles are defined per role:
  `explore` (read/list/search/doc_search/skill_search), `edit`
  (+ write/edit inside `write_globs`), `run` (+ shell allowlist). The model
  picks a profile by name; it cannot invent tools.
- **D3 — Scope can only shrink.** A subagent's permissions = intersection of
  the requested profile and the parent's permissions. Write globs must be a
  subset of the parent's (and of its worktree, T07).
- **D4 — Concurrent writers are serialized per path.** If two subagents with
  `edit` overlap on globs, the second spawn is refused with a clear message
  (simple path-lock table). *Rationale:* avoid silent clobbering without
  building merge logic.
- **D5 — Report contract.** Subagents return a short structured report
  (`report_to_parent` with `summary` ≤ N tokens + `files_changed` +
  `findings`). The parent never receives the subagent transcript.
- **D6 — Depth stays 1 by default**, configurable per role (max 2). Budgets
  per profile.

## Technical requirements

- `thread_scopes` + columns: `model_override TEXT`, `profile TEXT`,
  `write_globs_json TEXT`.
- `path_locks(path_glob, thread_id, acquired_at)` released on close/stop and
  reconciled on restart.
- Role config additions (`agent_roles.permissions_json.subagents`):
  `{ max_depth, max_concurrent, profiles: { explore: {...}, edit: {...} } }`.
- Prompt guidance block per role: when to delegate (lookups, summaries,
  mechanical edits) vs do it yourself (design decisions).
- Usage: `message_usage` already records model per message; add a rollup
  `subagent_cost_usd` per parent turn shown in `/usage` and run summaries.

## Implementation plan

1. Model override plumbing in `DynamicModelSource` by thread id.
2. Profiles + intersection logic + runtime gate (extend the existing worker
   gate in `execute_synchronous`).
3. Path locks + reconciliation.
4. Structured report validation.
5. Prompt guidance + docs; update `tests/p1_subagents.rs` (read-only default
   still holds when no profile is given).

## Acceptance tests

- Subagent with `explore` uses `subagent_model`; usage row shows it.
- `edit` subagent cannot write outside parent's globs or outside worktree.
- Two overlapping `edit` subagents → second refused.
- Parent context grows only by the report size, not the child transcript.
- Kill daemon with an `edit` subagent running → lock released on restart,
  parent notified once.

## Risks / open questions

- Cheap models may produce low-quality edits; keep `edit` off by default for
  roles where quality matters, and let QA nodes catch regressions.
