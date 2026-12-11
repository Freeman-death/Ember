# T10 — Skill search instead of the full skill catalogue

- **Milestone:** M4 Tools · **Depends on:** T09 (index module) · **Blocks:** T15
- **Size:** S

## Summary

Stop injecting every skill's name + description into every prompt. Agents
call `skill_search {query}` to find relevant skills by keyword, then
`load_skill` the one they need. Saves tokens on every turn and scales to
hundreds of skills.

## Context (today)

`assemble_prompt` (`src/agent.rs:151-190`) lists all skills from the
`skills` table into the root prompt; `load_skill` activates per thread with
body-hash verification (`src/skills.rs`, `tests/p1_skills.rs`).

## Design decisions

- **D1 — Catalogue mode per role:** `list` (current behaviour, fine for < ~15
  skills), `search` (default), `pinned` (only `agent_roles.skills_json`
  pre-activated + search). *Rationale:* small setups keep zero-friction.
- **D2 — Index name, description, tags, keywords and headings** of the skill
  body (headings only, not full body) in an FTS5 table in the main DB.
- **D3 — Frontmatter extension:** optional `tags: []`, `keywords: []`,
  `roles: []` (which roles it's relevant to). Ranking boosts skills whose
  `roles` contains the caller's role.
- **D4 — Prompt keeps a one-line hint** ("N skills available; use
  skill_search") instead of the list.
- **D5 — Activation path unchanged** (explicit, per thread, hash-verified).

## Technical requirements

- `CREATE VIRTUAL TABLE skills_fts USING fts5(name, description, tags,
  keywords, headings, tokenize='porter unicode61')`, rebuilt on skill
  discovery refresh.
- Tool `skill_search {query, k?=5}` → `[{name, description, score}]`.
- `/skills <query>` in TUI and channels.
- Role field `skill_catalog_mode`.

## Implementation plan

1. Frontmatter parser additions (`src/skills.rs`).
2. FTS table + refresh hook in `refresh_skill_registry`.
3. Tool + role mode + prompt change in `assemble_prompt`.
4. Update `tests/p1_skills.rs` for search mode; add ranking tests.

## Acceptance tests

- With 200 synthetic skills, root prompt size does not grow with skill count
  in `search` mode.
- `skill_search "docker logs"` ranks the devops skill first; role boost works.
- `list` mode reproduces current behaviour byte-for-byte.
