# Ember — autonomous execution ledger

Single progress ledger for coding agents. Scope and acceptance live in the
T-cards and GitHub issues; this file records **where the work actually is**.
Read [`agent.md`](../../agent.md) before changing it or claiming work.

Verified against `development` at `b0f2568` on 2026-12-16.

- [ ] Add `ember profile create` and `ember profile edit` for local prompt profiles ([PR #114](https://github.com/Freeman-death/Ember/pull/114)).

- [ ] Agent prompt profile switcher ([PR #113](https://github.com/Freeman-death/Ember/pull/113)). Add a persisted selection
  for interactive agent prompts, expose it through the local CLI, and verify
  restart and daemon snapshot behavior.

- [ ] Live agent profile picker in the in-process and daemon TUI.

Local work awaiting merge on top of development `1edc5b9`:

- [ ] T05 runtime on `codex/t05-runtime` at `507c690`. See [agent operation](../WORKFLOW-AGENTS.md) and [permissions](../WORKFLOW-TOOLS.md).
- [ ] T19 slice 1 on `codex/t19-offline-eval`, stacked on T05. See [offline fixtures](../../evals/README.md).

## How to use this ledger

Use the linked issues and T-cards for scope and acceptance. The lead agent
records claims with the branch or PR link and marks work complete after
merge evidence is available. Verify GitHub and the tree before acting on
a status entry.

## Current focus

- **Next: [T19 slice 1](T19-evaluation-harness.md)** — establish the offline benchmark after T03, before T05. See the [implementation order](00-INDEX.md#implementation-order).
- [#30](https://github.com/Freeman-death/Ember/issues/30) T05 steps 1–2 merged. Next, resolve per-thread prompts and models and coordinate [T20 slices 1–2](T20-agent-safety.md).
- T02 ([#27](https://github.com/Freeman-death/Ember/issues/27)) and all eight steps of T03 ([#28](https://github.com/Freeman-death/Ember/issues/28)) are merged. T05 precedes [#29](https://github.com/Freeman-death/Ember/issues/29) T04.
- [#31](https://github.com/Freeman-death/Ember/issues/31) tracks the v0.3.0 release gate, including the outstanding ASCII brand and splash.
- CLI and TUI changes merged in [PR #79](https://github.com/Freeman-death/Ember/pull/79). [#40](https://github.com/Freeman-death/Ember/issues/40) remains open. Paste passed through a private macOS pasteboard and tmux at 60×18 and 80×24. GUI Cmd+V remains unverified.
- Migrations through 0012 are registered. Check `MIGRATIONS` in `src/migrate.rs` before assigning another number.

## Phase 0 — foundations (complete)

- [x] T00/T00b/T00c/T00d quality hardening — landed via PR #16
- [x] T01 slice 1: versioned migration framework — `src/migrate.rs` (T00 Q4, PR #16)
- [x] T01 slice 2: durable event store + migration 0004 — `src/store/events.rs` (commits `3a053f0`, `4dcf619`)
- [x] T01 slice 3: bounded dispatcher — `src/dispatcher.rs` (PR #19)
- [x] T17 Hermes decoupling + security freeze — landed via PR #17
- [x] Global engineering prompt (`agent.md`, `AGENTS.md`) — PR #32
- [x] v0.3.0 requirements; owner ratified option A (T05 included) — PR #33

## Phase 1 — v0.3.0 daemon core + workflow foundations

Release gate and tracking: milestone **v0.3.0**, issue **#31**. Required
order: **#23 → #24 → #25/#26 → #27 → #28 → #30 → #29**.

### #23 — T01 slice 4: daemon process ✅ PR #34

- [x] Instance lock and `daemon_state` ownership (`daemon/mod.rs`, `lock.rs`)
- [x] D2 runtimes: I/O runtime + dedicated Infinity `LocalSet` thread
- [x] Structured, bounded, secret-free daemon logs
- [x] Minimal `daemon [--foreground]` CLI and startup reclaim
- [x] SIGTERM/SIGINT bounded drain with recoverable unfinished claims
- [x] systemd/Docker foreground units and ops documentation

### #24 — T01 slice 5: control socket + CLI ✅ PR #35

- [x] Versioned bounded JSON-lines protocol with correlated ids
- [x] Owner-only control socket, stale-socket handling, connection limits
- [x] `status`, `runs.list`, `events.tail`, `shutdown`
- [x] Soft/hard pause and resume through existing queue filters
- [x] Operational CLI (`status`, `pause`, `resume`, `events`); store `--http`
- [x] Protocol, follow/disconnect, and daemon-error documentation

### #25 — T01 slice 6: TUI client mode

- [x] Merged in [PR #36](https://github.com/Freeman-death/Ember/pull/36).

### #26 — T01 slice 7: ingress merge

- [x] Merged in [PR #37](https://github.com/Freeman-death/Ember/pull/37).

### ASCII brand + splash (release gate, no dedicated issue yet)

- [ ] Rebase/isolate `feat-ascii-brand` onto current `development`
- [ ] Resolve `src/theme.rs` ownership and integrate `src/ascii.rs` + TUI hooks
- [ ] Verify splash gates: `--fake`, `--once`, non-TTY, `EMBER_NO_SPLASH=1`, key skip
- [ ] Review expected S2/S3 showcase changes against the binding TUI decisions
- [ ] Merge PR with `ci.sh --full` evidence and 24/24 screenshots

### #27 — T02: workflow definitions as database tables

- [x] Migration 0005 and definition store ([#39](https://github.com/Freeman-death/Ember/pull/39))
- [x] Versioned graph model and typed per-kind configs ([#68](https://github.com/Freeman-death/Ember/pull/68))
- [x] Deterministic canonical serialization and graph checksum ([#69](https://github.com/Freeman-death/Ember/pull/69))
- [x] Full validation incl. SCC cycle guards and injected `RoleCatalog` ([#70](https://github.com/Freeman-death/Ember/pull/70))
- [x] Transactional draft/publish/archive/edit; published versions immutable ([#71](https://github.com/Freeman-death/Ember/pull/71))
- [x] Canonical YAML/JSON import/export + `workflow defs` CLI ([#72](https://github.com/Freeman-death/Ember/pull/72))
- [x] Idempotent `legacy-app`/`legacy-service` seeds + workflow format docs ([#73](https://github.com/Freeman-death/Ember/pull/73))

### #28 — T03: workflow runner

- [x] Migration 0009 and the runs/node-runs/traversals store ([#74](https://github.com/Freeman-death/Ember/pull/74))
- [x] Pure transactional runner reducer with deterministic event dedup keys ([#77](https://github.com/Freeman-death/Ember/pull/77))
- [x] Output-port routing + atomic traversal guards and `on_exhausted` ([#78](https://github.com/Freeman-death/Ember/pull/78))
- [x] Split/foreach/join branch tokens, concurrency caps, failure-aware settlement ([#81](https://github.com/Freeman-death/Ember/pull/81))
  - Default `settings_json.max_concurrency` to dispatcher concurrency.
  - Test five foreach items with one failure. Verify the cap and require `join all` to emit `fail` only after all five settle.
  - Verify `join any` cooperatively cancels remaining branches.
- [x] Auto/step, breakpoints, continue, rerun, skip, pause/resume and cooperative cancel ([#82](https://github.com/Freeman-death/Ember/pull/82), `3615947`)
  - All 45 runner tests passed, including single-token continuation, immutable reruns, replay after reopen and cancellation without branch refill.
  - Full native CI, [Linux CI](https://github.com/Freeman-death/Ember/actions/runs/49659519660) and 20/20 restart runs passed.
- [x] Built-in start, condition and end executors, audit-only notify, explicit failures for command, agent and gate ([#84](https://github.com/Freeman-death/Ember/pull/84), `498fcba`)
  - All 53 runner tests passed, including branch isolation, cancellation, atomic notification audit and replay conflict checks.
  - Full native CI, [Linux CI](https://github.com/Freeman-death/Ember/actions/runs/49663521592) and 20/20 restart runs passed.
- [x] Daemon handlers, `runs.status` pause backing, usage accounting and budget pauses ([#86](https://github.com/Freeman-death/Ember/pull/86), `bd577b7`)
  - All 63 runner tests passed, including daemon restart, two-branch pause/resume, cancellation and idle budget enforcement.
  - Full native CI, [Linux CI](https://github.com/Freeman-death/Ember/actions/runs/49666249869) and 20/20 restart runs passed. Built-ins acknowledge cancellation immediately. Live worker interrupts and timeouts belong with T04/T05 executors.
- [x] Run CLI and owner socket methods ([#88](https://github.com/Freeman-death/Ember/pull/88), `0cdffa5`). The daemon owns orchestration.
  - All 64 runner and 8 CLI tests passed, including version pinning, step/rerun recovery, selector validation and ASCII graph inspection.
  - Full native CI, [Linux CI](https://github.com/Freeman-death/Ember/actions/runs/49684376011), 20/20 restart checks and 160/160 concurrent socket probes passed. [PR evidence](https://github.com/Freeman-death/Ember/pull/88) covers all seven T03 acceptance cases.

### T19 — offline evaluation baseline

- [ ] Define and load checksummed task fixtures and suites.
- [ ] Run the scripted offline tier through the daemon in CI before T05.

### #30 — T05: agent roles + workflow agents (before #29)

Step 1 merged in [PR #109](https://github.com/Freeman-death/Ember/pull/109)
(`e33ceb5`). [Linux CI](https://github.com/Freeman-death/Ember/actions/runs/49807336193)
passed all six new role and migration regressions. Independent review passed.

Step 2 merged in [PR #110](https://github.com/Freeman-death/Ember/pull/110)
(`ff8641a`). Independent review and [Linux CI](https://github.com/Freeman-death/Ember/actions/runs/49808754017)
passed, including four seed tests. The main role preserves the installed prompt
and specialist roles start with no granted tools. Full native Mac checks and
screenshots remain unverified. Runtime routing is the next step.

Default prompt storage merged in [PR #62](https://github.com/Freeman-death/Ember/pull/62).

- [x] Migration 0012, versioned role store and rebuilt role/run metadata tables
- [ ] Land T20 slice 1 with T05 — classify tools and check registry coverage.
- [ ] Land T20 slice 2 with T05 — propagate trust labels and taint through approval checks.
- [x] Role model/prompts/idempotent import; exact existing prompt seeded as `main`
- [ ] Role-aware prompt/model resolution with explicit unknown-model failure
- [ ] Advertised and runtime tool permission enforcement (built-ins included)
- [ ] Structured `complete_node` validation + deduped completion event
- [ ] Fresh-root workflow agent executor with pinned role and one-reminder failure
- [ ] Persisted daemon-brokered unattended approvals; explicit role policy only. Keep unattended auto-approval disabled until T20 is complete.
- [ ] Role CLI/run tools; edits versioned without mutating running attempts

### #29 — T04: P2 gates/evidence/rework on graph nodes

Step 1 merged in [PR #108](https://github.com/Freeman-death/Ember/pull/108)
(`c4447e0`). [Linux CI](https://github.com/Freeman-death/Ember/actions/runs/49717651237)
passed all 20 P2 tests and the new cross-run isolation regression.
Independent review passed. Reviewer identity still depends on #30.

- [x] Pure extraction to `src/workflow/evidence.rs`; preserve all 20 current P2 tests
- [ ] Next available migration and transactional legacy workflow/stage/evidence migration
- [ ] Revision-scoped evidence model; re-snapshot invalidates prior approvals
- [ ] Confined command executor with additive `env_allow`, timeout, hashed logs/tail
- [ ] Snapshot declarations + evidence gates and exact revision-bound approvals
- [ ] Consume T05 reviewer evidence; guarded rework; safe promotion/external records
- [ ] Deprecation-warning legacy CLI wrappers through `user.command` events
- [ ] Port all 20 P2 tests without weakening, then remove `stage_template()`

## Phase 2 — v0.3.0 release candidate and publication

- [ ] Confirm every Phase 1 issue is closed with its merge PR linked on #31
- [ ] `EMBER_CI_MODE=native ./scripts/ci.sh --full` exit 0 on the release candidate
- [ ] Test count ≥ v0.2.0; `p1_subagents` 50/50 under load; `p0_restart` 20/20
- [ ] T01 acceptance evidence: replay/restart/pause/lock/drain/client/ingress
- [ ] T03 acceptance evidence: step/rerun/rework-cap/foreach-join/restart-resume
- [ ] T05 acceptance evidence: role usage/tool denial/completion/version pinning
- [ ] T04 acceptance evidence: 10 card behaviours + all 20 existing P2 tests
- [ ] v0.2.0 DB migration fixtures and `ember update`/rollback verified
- [ ] README/ARCHITECTURE/INDEX updated; `Cargo.toml` + `Cargo.lock` = `0.3.0`
- [ ] Open `release: v0.3.0` PR to `main` with full evidence; owner approves exact SHA
- [ ] VPS draft assets uploaded and checksums verified; publish tag `v0.3.0`
- [ ] Close milestone v0.3.0 and record the release in this ledger

## Phase 3 — post-v0.3.0 roadmap (refine into issues before starting)

Do not start these incidentally while completing v0.3.0. When activating a
card, create/refine its issue, add PR-sized steps here, and identify new
migration versions only after rebasing.

- [ ] T06 — in-thread subagents: cheap model + scoped writes (depends T05)
- [ ] T07 — git worktree isolation per workflow agent (depends T05/T06)
- [ ] T08 — native DevOps tools: SSH, logs, Docker (depends T01)
- [ ] T09 — doc search tool
- [ ] [T18](T18-knowledge-layer.md) — reuse the T09 index and T05 roles for curated knowledge and the T15 inbox.
- [ ] T10 — skill search instead of full catalogue injection
- [ ] T11 — GitHub tools and webhooks (depends T03)
- [ ] T12 — channel layer: outbox, inbound commands, identities (depends T01/T03)
- [ ] T13 — Telegram two-way adapter (depends T12)
- [ ] [T20](T20-agent-safety.md) — finish safety controls before unattended T08, T11 or T13 use.
- [ ] [T19](T19-evaluation-harness.md) — live evaluation tier after T05, T04, T07 and remaining T20 controls.
- [ ] T14 — evolve mode: per-agent settings and `/evolve` control (depends T05)
- [ ] T15 — evolve engine: reflection, versioned changes, rollback (depends T01/T14/T18)
- [ ] T16 — visual workflow editor, n8n-style (depends T02/T03)
- [ ] Remove the `ember-ingress` compatibility wrapper only after its full
      compatibility release (separate issue; not part of #26)

## Standing work on every active step

- [ ] Branch from latest `development`; keep one concern per PR and pure moves separate
- [ ] Add regression/acceptance tests; never weaken existing assertions
- [ ] Run fmt, locked clippy `-D warnings`, locked tests, and named focused suites
- [ ] Update the relevant issue, this ledger, and affected docs with real evidence
- [ ] Use subagents for independent exploration/implementation/review; lead integrates
