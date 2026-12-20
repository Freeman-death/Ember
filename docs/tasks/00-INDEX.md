# Ember task roadmap — index

[Release review and remaining audit gates](../releases/v0.3.0-review.md) · #31, #136, #138, #146 and #165 remain open. The v0.3.0 release candidate is tag `v0.3.0-rc1` = commit `c6a1d9dbc3` (tree `003df360137`).

The T-card roadmap (T00 quality hardening, then T01–T20 feature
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
| [T01](T01-daemon-event-queue.md) | Daemon, schema migrations and durable event queue | **Done** — slices 1–7 all landed on `development`: 1 migrations framework (T00 Q4), 2 event store (PR #18), 3 dispatcher loop (PR #19), 4 daemon process (PR #34), 5 control socket + CLI (PR #35), 6 TUI client mode (PR #36), 7 ingress merge (PR #37) |
| [T02](T02-workflow-definitions-tables.md) | Workflow definitions as database tables | **Done** — [#27](https://github.com/Freeman-death/Ember/issues/27) |
| [T03](T03-workflow-runner.md) | Workflow runner (auto + step mode) | **Done** — [#28](https://github.com/Freeman-death/Ember/issues/28) |
| [T04](T04-port-p2-gates-evidence.md) | Port P2 gates, evidence and rework into workflow nodes | Done in #130, including workflow `env_allow` |
| [T05](T05-agent-roles-workflow-agents.md) | Agent roles table and workflow agents | Done in #117 |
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

| Card | Scope | Depends on | Status |
|---|---|---|---|
| [T18](T18-knowledge-layer.md) | Knowledge layer: curated, searchable, expiring project/domain knowledge | T09, T05 | Deferred to v0.4.0 |
| [T19](T19-evaluation-harness.md) | Evaluation harness: repeatable success/cost/time benchmarks and regression gate | T03 (T05, T04, T07 for live tasks) | Offline tier merged in #118. Live tier deferred. |
| [T20](T20-agent-safety.md) | Agent safety: taint tracking, credential broker, egress, tripwires, halt | T05, T04 | Slices 1–2 merged in #129. Remaining controls deferred. |

## Implementation order

T03 → T19 (slice 1, offline tier) → T05 + T20 (slices 1–2) → T04 →
T07 → T09 → T18 → T12/T13 → T11 → T08 → T20 (remaining slices) →
T19 (live tier) → T14/T15 → T16

- Start T19's offline tier immediately after T03 so later changes run against
  a repeatable baseline. Its first slice includes the fixture loader and
  scripted CI runner, items 1–2 of the card's implementation plan.
- Land T20 slices 1–2 with T05. Keep unattended auto-approval disabled
  until the rest of T20 is complete, even for roles with a worktree policy.
- Build T18 after T09 to reuse its index and before T15 so evolve proposals
  have a review inbox.
- T13, T11 and T08 can be developed earlier. Require completed T20,
  including credential brokering, egress controls and action caps, before
  using any of them in unattended runs.

**Optional future T21 — observability.** No card yet. Trace runs through
nodes, agent rounds and tool calls, report per-node cost and support
OpenTelemetry-compatible export.

## Frozen areas

* **P5–P7 security mode is FROZEN** (`docs/P5.md`, `docs/P6.md`,
  `docs/P7.md`). In code it lives behind the cargo feature
  `security` (default off): `src/security*.rs` and the
  `ember-security-service` binary are excluded from default
  builds, and their tests (`p5_mode_scope`, `p6_catalog_skills`,
  `p7_service`) only compile with `--features security`.
  Unfreezing requires a new T-card and an explicit decision —
  do not grow the frozen surface incidentally.
