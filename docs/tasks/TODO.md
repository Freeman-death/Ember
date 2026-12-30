# Ember — autonomous execution ledger

[Release review and remaining audit gates](../releases/v0.3.0-review.md) · #31 and #136 remain open.

Single progress ledger for coding agents. Scope and acceptance live in the
T-cards and GitHub issues; this file records **where the work actually is**.
Read [`agent.md`](../../agent.md) before changing it or claiming work.

At `a9f674b` the [audit register](../perf/AUDIT-v0.3.0.md) records the
merged changes and outstanding verification. [#190](https://github.com/Freeman-death/Ember/pull/190) corrected a startup claim after shutdown.
Synchronous SQLite operations can delay signal observation. Source test
annotations reached 954 from 888 at `25a6d16`.

Historical checkpoint at `17d7045` on 2026-12-17.
The source inventory grew from 353 test annotations at `v0.2.0` to 824.
Count each revision with `git grep -E '^ *#\[(tokio::)?test' <rev> -- '*.rs' | wc -l`.
Runtime counts vary by feature and platform. The #122 native gate passed
722 default tests and 806 with security enabled.

- [ ] Add `ember profile create` and `ember profile edit` for local prompt profiles ([PR #114](https://github.com/Freeman-death/Ember/pull/114)).

- [ ] Agent prompt profile switcher ([PR #113](https://github.com/Freeman-death/Ember/pull/113)). Add a persisted selection
  for interactive agent prompts, expose it through the local CLI, and verify
  restart and daemon snapshot behavior.

- [ ] Live agent profile picker in the in-process and daemon TUI.

- [x] [T05 runtime](../WORKFLOW-AGENTS.md) and [tool permissions](../WORKFLOW-TOOLS.md) merged in [#117](https://github.com/Freeman-death/Ember/pull/117) (`a450e44`).
- [x] [T19 offline evaluation](../../evals/README.md) merged in [#118](https://github.com/Freeman-death/Ember/pull/118) (`4192a26`).

## How to use this ledger

Use the linked issues and T-cards for scope and acceptance. The lead agent
records claims with the branch or PR link and marks work complete after
merge evidence is available. Verify GitHub and the tree before acting on
a status entry.

## Current focus

- [ ] [#205](https://github.com/Freeman-death/Ember/issues/205) — SemVer-safe preview versions on `fix/031-preview-semver` (v0.3.1).

- T00e WP-1 claimed on `codex/t00e-wp1` — [PR #90](https://github.com/Freeman-death/Ember/pull/90) measures statement caching.
  Dispatcher startup prepares the normal batch claim without executing it.
  If the connection is busy or preparation fails, the daemon logs
  `dispatcher.claim_prewarm.skipped` and the first claim prepares as usual.
  SQLite synchronous stays FULL. WP-2 awaits review.

- [ ] [#208](https://github.com/Freeman-death/Ember/issues/208) — single-owner socket detach on `fix/031-detach-owner`.

- [Release acceptance evidence](../releases/v0.3.0-evidence.md) merged in #131. Candidate verification is underway.
- T19 live evaluation and reports remain tracked by [#106](https://github.com/Freeman-death/Ember/issues/106).
- [#31](https://github.com/Freeman-death/Ember/issues/31) tracks the v0.3.0 release gate, including the merged [ASCII brand and splash](https://github.com/Freeman-death/Ember/pull/125).
- CLI and TUI changes merged in [PR #79](https://github.com/Freeman-death/Ember/pull/79). [#40](https://github.com/Freeman-death/Ember/issues/40) remains open. Paste passed through a private macOS pasteboard and tmux at 60×18 and 80×24. GUI Cmd+V remains unverified.
- Migrations through 0019 (`context_trust`) are registered. Check `MIGRATIONS` in `src/migrate.rs` before assigning another number.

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

- [x] Rebase/isolate `feat-ascii-brand` onto current `development`
- [x] Resolve `src/theme.rs` ownership and integrate `src/ascii.rs` + TUI hooks
- [x] Verify splash gates: `--fake`, `--once`, non-TTY, `EMBER_NO_SPLASH=1`, key skip
- [x] Review expected S2/S3 showcase changes against the binding TUI decisions
- [x] Merge PR with `ci.sh --full` evidence and 24/24 screenshots

[PR #125](https://github.com/Freeman-death/Ember/pull/125) merged as `633f013`.
[Linux CI](https://github.com/Freeman-death/Ember/actions/runs/50066743428) passed.
The native gate verified 24 screenshots in each mode.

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

- [x] Define and load checksummed task fixtures and suites.
- [x] Run the scripted offline tier through the daemon in CI.

### #30 — T05: agent roles + workflow agents (before #29)

Step 1 merged in [PR #109](https://github.com/Freeman-death/Ember/pull/109)
(`e33ceb5`). [Linux CI](https://github.com/Freeman-death/Ember/actions/runs/49807336193)
passed all six new role and migration regressions. Independent review passed.

Step 2 merged in [PR #110](https://github.com/Freeman-death/Ember/pull/110)
(`ff8641a`). Independent review and [Linux CI](https://github.com/Freeman-death/Ember/actions/runs/49808754017)
passed, including four seed tests. The main role preserves the installed prompt
and specialist roles start with no granted tools. The combined T05/T19 native gate passed both screenshot suites.

Default prompt storage merged in [PR #62](https://github.com/Freeman-death/Ember/pull/62).

- [x] Migration 0012, versioned role store and rebuilt role/run metadata tables
- [x] T20 slice 1 merged in [#129](https://github.com/Freeman-death/Ember/pull/129) — classify tools and check registry coverage.
- [x] T20 slice 2 merged in [#129](https://github.com/Freeman-death/Ember/pull/129) (`4cbefc1`) — propagate trust labels and taint through approval checks.
- [x] Role model/prompts/idempotent import; exact existing prompt seeded as `main`
- [x] Role-aware prompt/model resolution with explicit unknown-model failure
- [x] Advertised and runtime tool permission enforcement (built-ins included)
- [x] Structured `complete_node` validation + deduped completion event
- [x] Fresh-root workflow agent executor with pinned role and one-reminder failure
- [x] Persisted daemon-brokered unattended approvals; explicit role policy only. Keep unattended auto-approval disabled until T20 is complete.
- [x] Role CLI/run tools; edits versioned without mutating running attempts

### #29 — T04: P2 gates/evidence/rework on graph nodes

Step 1 merged in [PR #108](https://github.com/Freeman-death/Ember/pull/108)
(`c4447e0`). [Linux CI](https://github.com/Freeman-death/Ember/actions/runs/49717651237)
passed all 20 P2 tests and the new cross-run isolation regression.
Independent review passed. T05 now supplies the role and version for reviewer evidence.

- [x] Pure extraction to `src/workflow/evidence.rs`; preserve all 20 current P2 tests
- [x] Migration 0017 and transactional legacy workflow projection merged in [#119](https://github.com/Freeman-death/Ember/pull/119) (`1d1a2b3`).
- [x] Revision-scoped evidence and approval invalidation merged in [#120](https://github.com/Freeman-death/Ember/pull/120) (`2f9cb2f`).
- [x] Confined command execution and revision-bound test evidence merged in [#121](https://github.com/Freeman-death/Ember/pull/121) (`3aadc19`). [CI](https://github.com/Freeman-death/Ember/actions/runs/49954831526) passed with 30 graph tests and 20 P2 tests.
- [x] Snapshot declarations, evidence gates and exact revision-bound approvals merged in [#122](https://github.com/Freeman-death/Ember/pull/122) (`17d7045`).
  [CI](https://github.com/Freeman-death/Ember/actions/runs/50055322932) passed. The 52 graph tests include
  `approval_survives_restart_and_binds_exact_attempt_and_generation`,
  `identical_snapshot_invalidates_pending_and_queued_gate_decisions` and
  `failed_branch_cannot_be_masked_by_another_test_pass`. All 20 P2 tests passed.
- [x] T05 reviewer evidence, guarded rework and safe promotion merged in [#123](https://github.com/Freeman-death/Ember/pull/123) (`6b2dc6c`). [CI](https://github.com/Freeman-death/Ember/actions/runs/50066280302) passed with 66 graph tests and all 20 P2 tests.
- [x] Legacy `user.command` wrappers and workflow environment filtering merged in [#127](https://github.com/Freeman-death/Ember/pull/127) (`0630209`).
- [x] All 20 P2 cases preserved with graph coverage and stage template removed in [#130](https://github.com/Freeman-death/Ember/pull/130).

## Phase 2 — v0.3.0 release candidate and publication

- [x] Confirm every Phase 1 issue is closed with its merge PR linked on #31
- [ ] `EMBER_CI_MODE=native ./scripts/ci.sh --full` exit 0 on the release candidate
- [ ] Test count ≥ v0.2.0; `p1_subagents` 50/50 under load; `p0_restart` 20/20
- [x] T01 acceptance evidence: replay/restart/pause/lock/drain/client/ingress
- [x] T03 acceptance evidence: step/rerun/rework-cap/foreach-join/restart-resume
- [x] T05 acceptance evidence: role usage/tool denial/completion/version pinning
- [x] T04 acceptance evidence: 10 card behaviours + all 20 existing P2 tests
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
- [ ] [T20](T20-agent-safety.md) — credential broker. Unattended T08, T11 and T13 use waits for T20.
- [ ] T20 — egress policy
- [ ] T20 — tripwires
- [ ] T20 — `/halt`
- [ ] [T19](T19-evaluation-harness.md) — live evaluation tier after T05, T04, T07 and remaining T20 controls.
- [ ] T14 — evolve mode: per-agent settings and `/evolve` control (depends T05)
- [ ] T15 — evolve engine: reflection, versioned changes, rollback (depends T01/T14/T18)
- [ ] T16 — visual workflow editor, n8n-style (depends T02/T03)
- [ ] T00e — dispatcher wakeup
- [ ] T00e — event retention
- [ ] T00e — async database access
- [ ] T00e — silent-failure policy
- [ ] T00e — sleep-poll removal
- [ ] T00e — benchmarks
- [ ] Remove the `ember-ingress` compatibility wrapper only after its full
      compatibility release (separate issue; not part of #26)

## Standing work on every active step

- [ ] Branch from latest `development`; keep one concern per PR and pure moves separate
- [ ] Add regression/acceptance tests; never weaken existing assertions
- [ ] Run fmt, locked clippy `-D warnings`, locked tests, and named focused suites
- [ ] Update the relevant issue, this ledger, and affected docs with real evidence
- [ ] Use subagents for independent exploration/implementation/review; lead integrates
