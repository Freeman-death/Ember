# Ember task roadmap — index

The T-card roadmap (T00 quality hardening, then T01–T17 feature
work) is tracked here. This index is the entry point referenced by
the frozen P5–P7 design docs. Work happens on the `development`
branch. The [progress ledger](TODO.md) records claims and links to merged work.

## Status

| Card | Scope | Status |
|---|---|---|
| [T00](T00-quality-hardening.md) | Quality hardening (no behaviour changes beyond documented exceptions): baseline, lint/tooling, dedup primitives, migrations, large-file splits, env allowlist, `unsafe` audit, axum ingress, error sweep, tests/coverage, scope+docs | **Done** — landed on `development` via PR #16; scorecard in [docs/QUALITY.md](../QUALITY.md) |
| [T00b](T00b-quality-follow-ups.md) | Quality follow-ups B1–B6 + A2–A4: Q5 splits, ingress hardening, cap-std confinement, typed errors, lints/coverage, migrations guardrail | **Done** — landed on `development` via PR #16 |
| [T00c](T00c-residual-closure.md) | Post-B5 residual closure: >80-line helper extractions, workflow errors split, shell-cwd cap-std confinement, `SessionError` | **Done** — landed on `development` via PR #16 |
| [T00d](T00d-closeout.md) | PR #16 closeout D0–D5: DROP history decision, TUI screenshot suite, `detach_at_dir` fd ownership, housekeeping, PR #15 closure, canonical-history landing | **Done** — landed on `development` via PR #16 (D5-DROP) |
| [T01](T01-daemon-event-queue.md) | Daemon, schema migrations and durable event queue | **Done** — slices 1–7 all landed on `development`: 1 migrations framework (T00 Q4), 2 event store (PR #18), 3 dispatcher loop (PR #19), 4 daemon process (PR #34), 5 control socket + CLI (PR #35), 6 TUI client mode (PR #36), 7 ingress merge (PR #37); the `runs` table itself remains T03 |
| [T02](T02-workflow-definitions-tables.md) | Workflow definitions as database tables | **In progress**. Schema and store landed in [PR #39](https://github.com/Freeman-death/Ember/pull/39). |
| [T03](T03-workflow-runner.md) | Workflow runner (auto + step mode) | Not started |
| [T04](T04-port-p2-gates-evidence.md) | Port P2 gates, evidence and rework into workflow nodes | Not started — carries the per-node `env_allow` requirement from T00b A3 |
| [T05](T05-agent-roles-workflow-agents.md) | Agent roles table and workflow agents | Not started |
| [T06](T06-in-thread-subagents.md) | In-thread subagents: cheap model + scoped writes | Not started |
| [T07](T07-git-worktree-isolation.md) | Git worktree isolation per workflow agent | Not started |
| [T08](T08-native-devops-tools.md) | Native DevOps tools (SSH, logs, Docker) | Not started |
| [T09](T09-doc-search-tool.md) | Doc search tool | Not started |
| [T10](T10-skill-search.md) | Skill search instead of the full skill catalogue | Not started |
| [T11](T11-github-tools-webhooks.md) | GitHub tools and webhooks | Not started |
| [T12](T12-channel-layer.md) | Channel layer (outbox, inbound commands, identities) | Not started |
| [T13](T13-telegram-adapter.md) | Telegram two-way adapter | Not started |
| [T14](T14-evolve-mode-settings.md) | Evolve mode: per-agent settings and `/evolve` control | Not started |
| [T15](T15-evolve-engine.md) | Evolve engine: reflection, versioned changes, rollback | Not started |
| [T16](T16-visual-workflow-editor.md) | Visual workflow editor (n8n-style) | Not started |
| [T17](T17-cleanup-hermes-security-freeze.md) | Cleanup: Hermes decoupling and security-mode freeze | **Done**. Security freeze and CI tiers landed in PR #16. Hermes decoupling and `ember import hermes` landed in [PR #17](https://github.com/Freeman-death/Ember/pull/17). |

## Frozen areas

* **P5–P7 security mode is FROZEN** (`docs/P5.md`, `docs/P6.md`,
  `docs/P7.md`). In code it lives behind the cargo feature
  `security` (default off): `src/security*.rs` and the
  `ember-security-service` binary are excluded from default
  builds, and their tests (`p5_mode_scope`, `p6_catalog_skills`,
  `p7_service`) only compile with `--features security`.
  Unfreezing requires a new T-card and an explicit decision —
  do not grow the frozen surface incidentally.
