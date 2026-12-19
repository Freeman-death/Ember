# T18 — Knowledge layer (shared, curated, searchable, expiring)

- **Milestone:** M2b Agents/Context · **Depends on:** T09 (index module), T05 (roles, briefs) · **Blocks:** T15 (lessons land here)
- **Size:** L
- **Repo rules that apply:** agent.md 13 (new tables only, no `ADD COLUMN`), 16–18 (async DB access, indexed queries, retention), 19 (no silent failures), 23 (deterministic tests)

## Summary

Give agents a shared, *curated* memory of each project or domain that survives
across runs and across roles: decisions, conventions, glossary, runbooks,
threat models, brand voice, personas, lessons learned. Knowledge is plain
markdown files with provenance and a review state, indexed for keyword search
and injected into briefs under a strict token budget. It replaces "read all
the docs" and "re-explain the project every run", which are the two biggest
sources of wasted tokens in a multi-agent factory.

## Context (today)

- `memory` table, scoped per root thread, with tombstones
  (`src/tools/memory.rs`): good for small user/thread facts, not for
  project-level knowledge shared by many agents.
- Skills (`src/skills.rs`): procedures, read-only, hash-verified.
- T09 plans a doc search index; T05 plans briefs for workflow agents; T15
  plans evolve proposals. None of them define *where durable project
  knowledge lives, who may write it, or when it expires*.

## Scope

File format, index, write/review path, read tools, freshness signals,
brief packing with budgets, role/scope access control, CLI.

## Out of scope

Vector embeddings (optional later), cross-project federation, UI (T16 can
render it later).

## Design decisions

- **D1 — Files are the source of truth, the DB is a rebuildable index.**
  Location: `<workspace>/.ember/knowledge/` for repo projects, or
  `<data-dir>/knowledge/<project-id>/` for non-repo domains (marketing,
  security engagements). Markdown + YAML frontmatter, human-editable, and
  git-versioned when inside a repo. Deleting the index loses nothing.
- **D2 — Typed documents.** Frontmatter fields: `id`, `title`, `kind`
  (`decision|convention|glossary|runbook|threat-model|brand|persona|fact|lesson`),
  `scope` (`project|domain|global`), `roles[]` (who may read; empty = all),
  `status` (`draft|reviewed|stale|superseded`), `source` (`user|run:<id>/<node>`),
  `confidence`, `created`, `updated`, `review_by`, `supersedes`,
  `anchors[]` (repo paths the doc describes).
- **D3 — Agents propose, reviewers promote.** Agents never write directly
  into reviewed knowledge. `knowledge_propose` writes a draft into
  `knowledge/_inbox/` with provenance. Promotion needs a human (`/knowledge
  review` via channels or CLI) or a `reviewer` role node in a workflow.
  Per-project policy can auto-promote low-risk kinds (e.g. `glossary`) but
  the default is review. *Rationale:* bad knowledge compounds; this is the
  main defence against evolve-mode drift and prompt-injection poisoning
  (T20 D7).
- **D4 — Reads are compact and cite their sources.** `knowledge_search`
  returns `{id, title, kind, status, snippet, path}`; `knowledge_get` returns
  one doc or one heading section, capped (default 2k tokens). Only
  `reviewed` docs by default; drafts only on explicit request and labelled.
- **D5 — Freshness is a first-class signal.** Default `review_by` by kind
  (fact 90 d, runbook 180 d, brand/persona 180 d, decision none). Stale docs
  are returned with `stale: true` and a warning. Docs with `anchors` are
  auto-flagged `needs_review` when a commit touches an anchored path (cheap
  `git diff --name-only` check on `git_commit` and on run start).
- **D6 — Briefs are packed, not dumped.** T05 `brief_template` gains
  `knowledge:` entries: pinned doc ids, role defaults, and queries. At node
  start the runner resolves them to the top-k docs under a token budget
  (default 1,500, per role configurable), always including doc ids so the
  agent can fetch more. The tokens injected are recorded per node
  (`node_runs.knowledge_tokens`) so cost is visible.
- **D7 — Run distillation, not run hoarding.** Run artifacts (plans, test
  summaries, decisions) stay under `runs/<run>/artifacts/`. At run end an
  optional `archivist` node (cheap model) proposes ≤ 300 words of durable
  decisions/lessons into the inbox. Transcripts are never stored as
  knowledge.
- **D8 — Access control by role and scope.** Tools filter by the caller's
  role (T05 permissions): the marketing role cannot read a security
  engagement's threat model unless granted. Writes pass a secret scanner
  (reuse the redaction patterns from `tests/q9_redaction.rs`); matches are
  rejected, not silently scrubbed.
- **D9 — Keyword search first (BM25/FTS5), no vectors in v1.** Same index
  module as T09; a re-ranker can be added behind the same tool interface.
- **D10 — Relationship to memory and skills.** `memory` stays for small
  per-user/thread preferences; skills stay procedures; knowledge is shared
  project/domain facts. T15 reflection writes *lessons* to the knowledge
  inbox, not straight to skills.

## Technical requirements

### Schema (next free migration; new tables only)

```sql
CREATE TABLE knowledge_docs (
  doc_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, path TEXT NOT NULL,
  kind TEXT NOT NULL, scope TEXT NOT NULL, status TEXT NOT NULL,
  title TEXT NOT NULL, roles_json TEXT NOT NULL DEFAULT '[]',
  source TEXT, confidence REAL, review_by INTEGER, updated_at INTEGER NOT NULL,
  content_hash TEXT NOT NULL, anchors_json TEXT NOT NULL DEFAULT '[]');
CREATE INDEX idx_knowledge_project_status ON knowledge_docs(project_id, status);
CREATE VIRTUAL TABLE knowledge_fts USING fts5(
  doc_id UNINDEXED, heading, body, tokenize='porter unicode61');
CREATE TABLE knowledge_events (          -- audit; retention 180 days
  id INTEGER PRIMARY KEY AUTOINCREMENT, doc_id TEXT, action TEXT NOT NULL,
  actor TEXT NOT NULL, run_id TEXT, at INTEGER NOT NULL, detail_json TEXT);
```

### Tools

`knowledge_search {query, kinds?, scope?, k?=5, include_drafts?}`,
`knowledge_get {id, section?}`, `knowledge_propose {kind, title, body,
roles?, anchors?, supersedes?}`, `knowledge_stale {limit}`.
All outputs size-capped; all calls audit-logged.

### CLI and channels

`ember knowledge init|add|search|get|review|stale|reindex|export`;
`/knowledge review|stale` (T12 grammar).

### Limits and budgets

Doc ≤ 32 KB, chunk ≤ 2 KB, inbox ≤ 200 pending (oldest rejected with a
notice), search p95 < 20 ms on 5k docs (benchmark in `scripts/bench.sh`),
reindex of 5k docs < 10 s, DB access only through the blocking-safe path
(agent.md rule 16).

## Implementation plan

1. Frontmatter parser, validation, secret scanner; `ember knowledge init/add`.
2. Index (reuse T09 module): incremental by hash, rebuild command, tests.
3. Read tools with role/scope filtering and size caps.
4. Propose → inbox → review flow (CLI first, channels via T12 later).
5. Freshness: `review_by`, anchor drift check on commit/run start, stale digest.
6. Brief packing in the T05 runner + per-node token accounting.
7. Archivist node template + docs (`docs/KNOWLEDGE.md`).

## Acceptance tests

- Rebuild from files yields an identical index (hash-checked).
- A role without access never sees a doc in search or get, nor via brief packing.
- A draft is never injected into a brief unless the node asks for drafts.
- Modifying an anchored file flags the doc `needs_review`.
- Secret-looking content is rejected on propose, with a clear error.
- Brief packing never exceeds the token budget; recorded tokens match.
- Duplicate proposals (same content hash) are collapsed.

## Risks / open questions

- Review fatigue: keep the inbox small and show diffs plus provenance;
  measure approve/reject ratios in T19.
- Keyword search misses synonyms: allow per-project synonym lists first,
  embeddings only if T19 shows retrieval is the bottleneck.
