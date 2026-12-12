# Ember — autonomous execution ledger

Single progress ledger for coding agents. Scope and acceptance live in the
T-cards and GitHub issues; this file records **where the work actually is**.
Read [`agent.md`](../../agent.md) before changing it or claiming work.

Last verified against `development` @ `244a319` (2026-12-11). Refresh this
line whenever the ledger is updated.

## How agents use this file

- `[ ]` pending · `[~]` claimed/in progress (append `— agent/session, branch`)
  · `[x]` merged into `development` with evidence linked · `⛔` blocked
  (append the blocking issue).
- At session start: read the ledger, then verify the current code, issues,
  and PRs. **Reality wins over a stale ledger.** Claim the first unblocked
  step you intend to finish; one active step per lead agent.
- Update it when claiming a step, after each merged PR, and before ending a
  session. Include PR/issue links. Never mark a step `[x]` for an unmerged
  branch, a red/unrun test, or a self-assessed "should work".
- Parallel workers report progress to the lead; **only the lead edits this
  file**, to avoid write races. A subagent's report is not merge evidence.
- Do not rewrite completed history. Correct stale entries with a new commit
  and, when needed, an issue comment explaining the correction.
- Detailed acceptance tests and file-level implementation guidance are in
  each linked issue; do not duplicate or weaken them here.

## Current focus

1. **#25 — T01 slice 6 (TUI client mode)**, then **#26 — slice 7**.
2. After T01: **#27 → #28 → #30 → #29**, strictly in that order.
3. Land the ASCII brand/splash before the v0.3.0 release candidate.
4. Migration sequence is a serialization point: expected `0005`=#27,
   `0006`=#28, `0007`=#30, `0008`=#29. Re-check `MIGRATIONS` after rebase.

---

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

- [ ] Pure extraction of the in-process `TuiDriver` seam from `src/cli/tui_host.rs`
- [ ] Serializable session/effect/`UiEvent`/approval DTOs in `src/daemon/protocol.rs`
- [ ] Reconnectable daemon session actor on the D2 thread (`src/daemon/session.rs`)
- [ ] Socket client adapter (`src/daemon/client.rs`, `src/cli/tui_client.rs`)
- [ ] TTY-only attach policy; in-process fallback; `--once`/REPL T7 parity
- [ ] Explicit in-process and daemon screenshot modes; both 24/24 green

### #26 — T01 slice 7: ingress merge

- [ ] Pure callback-recording trait extraction; legacy `CallbackStore` retained
- [ ] Webhook event enqueue/query with old idempotency key as dedup key
- [ ] Daemon listener and `webhook.*` routes (`src/daemon/ingress.rs`)
- [ ] Preserve HTTP limits/drains; idempotent dispatcher webhook handlers
- [ ] `http-ingress` feature + explicit `--http` wiring (feature alone opens no port)
- [ ] One-release `ember-ingress` compatibility wrapper + idempotent ledger import
- [ ] Add `http-ingress` suite to `scripts/ci.sh --full`; legacy assertions retained

### ASCII brand + splash (release gate, no dedicated issue yet)

- [ ] Rebase/isolate `feat-ascii-brand` onto current `development`
- [ ] Resolve `src/theme.rs` ownership and integrate `src/ascii.rs` + TUI hooks
- [ ] Verify splash gates: `--fake`, `--once`, non-TTY, `EMBER_NO_SPLASH=1`, key skip
- [ ] Regenerate/review stale S2/S3 showcase goldens without weakening assertions
- [ ] Merge PR with `ci.sh --full` evidence and 24/24 screenshots

### #27 — T02: workflow definitions as database tables

- [ ] Migration `0005` + definition store (`src/store/workflow_defs.rs`)
- [ ] Versioned graph model and typed per-kind configs (`src/workflow/def.rs`)
- [ ] Deterministic canonical serialization and graph checksum
- [ ] Full validation incl. SCC cycle guards and injected `RoleCatalog`
- [ ] Transactional draft/publish/archive/edit; published versions immutable
- [ ] Canonical YAML/JSON import/export + `workflow defs` CLI (justify `serde_yaml`)
- [ ] Idempotent `legacy-app`/`legacy-service` seeds + workflow format docs

### #28 — T03: workflow runner

- [ ] Migration `0006` + runs/node-runs/traversals store (`src/store/runs.rs`)
- [ ] Pure transactional runner reducer with deterministic event dedup keys
- [ ] Output-port routing + atomic traversal guards and `on_exhausted`
- [ ] Split/foreach/join branch tokens, concurrency caps, failure-aware settlement
- [ ] Auto/step/breakpoints/continue/rerun/skip/cooperative cancel
- [ ] Real basic executors; explicit-failure `command`/`agent` stubs (no fake success)
- [ ] Daemon handlers, `runs.status` pause backing, usage aggregation/budget pause
- [ ] Run CLI + socket methods; no client-side orchestration

### #30 — T05: agent roles + workflow agents (before #29)

- [ ] Migration `0007` + versioned role store and rebuilt role/run metadata tables
- [ ] Role model/prompts/idempotent import; exact existing prompt seeded as `main`
- [ ] Role-aware prompt/model resolution with explicit unknown-model failure
- [ ] Advertised and runtime tool permission enforcement (built-ins included)
- [ ] Structured `complete_node` validation + deduped completion event
- [ ] Fresh-root workflow agent executor with pinned role and one-reminder failure
- [ ] Persisted daemon-brokered unattended approvals; explicit role policy only
- [ ] Role CLI/run tools; edits versioned without mutating running attempts

### #29 — T04: P2 gates/evidence/rework on graph nodes

- [ ] Pure extraction to `src/workflow/evidence.rs`; all 17 P2 tests initially green
- [ ] Migration `0008` + transactional legacy workflow/stage/evidence migration
- [ ] Revision-scoped evidence model; re-snapshot invalidates prior approvals
- [ ] Confined command executor with additive `env_allow`, timeout, hashed logs/tail
- [ ] Snapshot declarations + evidence gates and exact revision-bound approvals
- [ ] Consume T05 reviewer evidence; guarded rework; safe promotion/external records
- [ ] Deprecation-warning legacy CLI wrappers through `user.command` events
- [ ] Port all 17 P2 tests without weakening, then remove `stage_template()`

## Phase 2 — v0.3.0 release candidate and publication

- [ ] Confirm every Phase 1 issue is closed with its merge PR linked on #31
- [ ] `EMBER_CI_MODE=native ./scripts/ci.sh --full` exit 0 on the release candidate
- [ ] Test count ≥ v0.2.0; `p1_subagents` 50/50 under load; `p0_restart` 20/20
- [ ] T01 acceptance evidence: replay/restart/pause/lock/drain/client/ingress
- [ ] T03 acceptance evidence: step/rerun/rework-cap/foreach-join/restart-resume
- [ ] T05 acceptance evidence: role usage/tool denial/completion/version pinning
- [ ] T04 acceptance evidence: 10 card behaviours + all 17 existing P2 intents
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
- [ ] T10 — skill search instead of full catalogue injection
- [ ] T11 — GitHub tools and webhooks (depends T03)
- [ ] T12 — channel layer: outbox, inbound commands, identities (depends T01/T03)
- [ ] T13 — Telegram two-way adapter (depends T12)
- [ ] T14 — evolve mode: per-agent settings and `/evolve` control (depends T05)
- [ ] T15 — evolve engine: reflection, versioned changes, rollback (depends T01/T14)
- [ ] T16 — visual workflow editor, n8n-style (depends T02/T03)
- [ ] Remove the `ember-ingress` compatibility wrapper only after its full
      compatibility release (separate issue; not part of #26)

## Standing work on every active step

- [ ] Branch from latest `development`; keep one concern per PR and pure moves separate
- [ ] Add regression/acceptance tests; never weaken existing assertions
- [ ] Run fmt, locked clippy `-D warnings`, locked tests, and named focused suites
- [ ] Update the relevant issue, this ledger, and affected docs with real evidence
- [ ] Use subagents for independent exploration/implementation/review; lead integrates
