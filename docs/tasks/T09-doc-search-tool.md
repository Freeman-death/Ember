# T09 — Doc search tool

- **Milestone:** M4 Tools · **Depends on:** — · **Blocks:** T10 (shared index code)
- **Size:** M

## Summary

A local full-text index over project documentation so an agent can ask
"where is the auth flow described?" and get back the best few matches — file
path, heading, line range and a 2–3 line snippet — then open only the
document it needs. Replaces "read every doc to find the right one".

## Context (today)

Tools `read`, `list`, `search` (substring/regex grep) in
`src/tools/local.rs`. No ranking, no index; agents often read whole files.

## Design decisions

- **D1 — SQLite FTS5 with BM25 ranking, no embeddings in v1.** FTS5 ships in
  rusqlite's `bundled` SQLite build (assert at startup with
  `pragma compile_options`). *Rationale:* zero new services, fast, local,
  deterministic, cheap. Embeddings can be added later as an optional
  re-ranker behind the same tool interface.
- **D2 — Chunk by structure.** Markdown/RST split by headings (keep the
  heading path, e.g. `Auth > Tokens > Refresh`); plain text by ~60-line
  windows; code files optional (doc comments only) via config.
- **D3 — Separate index DB** `<data-dir>/index/<repo-id>.db` so reindexing
  never contends with the main DB and can be deleted safely.
- **D4 — Incremental indexing** by `(path, mtime, size, content_hash)`; full
  rebuild command available. Worktrees (T07) reuse the base repo index plus a
  small overlay of changed files.
- **D5 — Results are tiny by design:** default `k = 5`, snippet ≤ 3 lines,
  total response capped (~1.5 KB). Follow-up is `read {path, start, end}`.

## Technical requirements

```sql
CREATE TABLE files (path TEXT PRIMARY KEY, mtime INTEGER, size INTEGER,
                    hash TEXT, kind TEXT, indexed_at INTEGER);
CREATE VIRTUAL TABLE chunks USING fts5(
  path UNINDEXED, heading, body, start_line UNINDEXED, end_line UNINDEXED,
  tokenize = 'porter unicode61');
```

- Tool `doc_search {query, k?, path_glob?, kind?}` →
  `[{path, heading, lines: "120-158", score, snippet}]` using
  `bm25(chunks, 0, 2.0, 1.0)` (heading weighted) and `snippet()`.
- Tool `doc_outline {path}` → heading tree with line numbers (cheap way to
  jump into a long doc).
- Config: `.ember/index.toml` per repo: include/exclude globs (default
  `**/*.md, **/*.mdx, **/*.rst, **/*.txt, docs/**`; exclude `node_modules`,
  `target`, `.git`, `dist`), max file size.
- Indexer runs: on daemon start (incremental), on `git_commit` in a worktree
  (changed files), and via `ember index [--rebuild]`.
- Shared crate module `src/index/` reused by T10.

## Implementation plan

1. Index DB + chunkers (markdown via `pulldown-cmark`, already a dependency).
2. Incremental indexer + CLI.
3. `doc_search` and `doc_outline` tools with output caps.
4. Prompt guidance: "search docs first, then read the matching range".
5. Benchmark on Ember's own `docs/` (should answer "where is the rework cap
   described?" with `docs/P2.md`).

## Acceptance tests

- Query returns ranked results with correct line ranges.
- Modify one file → only that file reindexed.
- Excluded paths never appear.
- Response size cap enforced with `truncated: true`.

## Risks / open questions

BM25 misses synonyms ("login" vs "authentication"); mitigate with an
optional synonyms table per repo, embeddings later if needed.
