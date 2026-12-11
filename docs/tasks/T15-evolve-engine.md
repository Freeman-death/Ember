# T15 — Evolve engine: reflection, versioned changes, rollback

- **Milestone:** M5 Evolve · **Depends on:** T14, T01, T10 · **Blocks:** —
- **Size:** M

## Summary

Instead of the agent constantly editing skills and memory mid-task (Hermes
style, expensive), Ember runs one short **reflection** after a node run or
session ends, using a cheap model and a compact digest. It proposes small,
typed changes (add/update memory facts, patch or create skills); every change
is versioned and can be reviewed and rolled back.

## Context (today)

- `memory` table with tombstones and scoped recall (`src/tools/memory.rs`).
- Skills are read-only imports with body hashes; bodies live in
  `~/.hermes/skills` or `<workspace>/.ember/skills` and are never written.

## Design decisions

- **D1 — Reflect after, not during.** Trigger events: `node.completed`
  (workflow agents), `session.idle` (main agent, after N minutes quiet),
  `run.finished`. Only when effective evolve level ≠ off (T14).
- **D2 — Digest, not transcript.** Input = node brief, completion summary,
  tool-call outcomes (names + success/fail + short error), user corrections
  ("no, do X instead"), rework reasons, and the list of currently loaded
  skills/memory keys. Hard cap (default 6k tokens).
- **D3 — Typed proposals.** The reflector must return JSON:
  `[{op: memory_add|memory_update|memory_delete|skill_patch|skill_create,
  target, content|diff, reason, confidence}]`. Unified diffs for skills.
  Invalid JSON → discard, no retry loop.
- **D4 — Ember-owned skill store.** Evolved skills live in
  `<data-dir>/skills/` (or `<workspace>/.ember/skills` if the repo opts in).
  Imported third-party skills (e.g. Hermes) are never edited in place; a
  patch to one creates an Ember-owned *override* copy.
- **D5 — Everything versioned.** `skill_versions` and `memory` history rows;
  `approval: review` puts proposals in a queue you approve via channels
  (`/evolve review`), `auto` applies those above a confidence threshold.
- **D6 — Budget + rate limits:** max cost per reflection, max reflections per
  role per day, cooldown per skill (avoid flip-flopping).

## Technical requirements

```sql
CREATE TABLE evolve_proposals (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  source_run_id TEXT, source_thread_id TEXT, role TEXT,
  op TEXT NOT NULL, target TEXT NOT NULL, payload TEXT NOT NULL,
  reason TEXT, confidence REAL, status TEXT NOT NULL, -- pending|applied|rejected|rolled_back
  created_at INTEGER NOT NULL, decided_at INTEGER, decided_by TEXT);
CREATE TABLE skill_versions (
  skill_name TEXT NOT NULL, version INTEGER NOT NULL,
  body TEXT NOT NULL, body_hash TEXT NOT NULL,
  proposal_id INTEGER, created_at INTEGER NOT NULL,
  PRIMARY KEY (skill_name, version));
ALTER TABLE memory ADD COLUMN source TEXT NOT NULL DEFAULT 'agent'; -- agent|evolve|user
ALTER TABLE memory ADD COLUMN supersedes_id INTEGER;
```

- Reflector role `reflector` (seeded, cheap model, no tools except returning
  JSON).
- Commands: `/evolve review` (list pending with [Apply] [Reject]),
  `/evolve history [skill]`, `/evolve rollback <proposal|skill@version>`.
- Skill search index (T10) refreshed after applied skill changes.

## Implementation plan

1. Digest builder from DB (no transcript replay).
2. Reflector call + JSON validation + proposal rows.
3. Apply/rollback for memory and skills (file write + version row + hash).
4. Review UX in channels/TUI.
5. Budgets, cooldowns, metrics (proposals applied/rejected per role).

## Acceptance tests

- Evolve off → no reflection rows, no cost.
- A user correction in a session yields a memory proposal; applying it makes
  the fact appear in the next session's recall.
- Skill patch creates version 2; rollback restores version 1 and the body
  hash check passes.
- Imported Hermes skill is never modified on disk.

## Risks / open questions

Bad lessons compound; keep `review` as the default approval mode until you
trust it, and show proposal diffs compactly.
