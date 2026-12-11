# T03 — Workflow runner (auto mode + step mode)

- **Milestone:** M1 Core · **Depends on:** T01, T02 · **Blocks:** T04, T05, T11, T12, T16
- **Size:** L

## Summary

An event-driven executor for workflow graphs. A node finishing emits an event;
the runner picks the outgoing edge, starts the next node(s), handles parallel
branches and joins, and stops in **step mode** before each node so you can
inspect output, edit the prompt and re-run. No script watches agents; the
runner is the only orchestrator.

## Context (today)

P2's engine is passive: nothing advances stages unless the CLI, a tool call or
`scripts/pilot-p2.sh` calls the next command.

## Scope

Run lifecycle, node execution contract, edge routing, split/foreach/join,
traversal guards, auto/step modes, breakpoints, re-run, cancel, CLI.

## Out of scope

What an agent node does internally (T05), evidence semantics (T04),
notifications (T12).

## Design decisions

- **D1 — Event-sourced progression.** Runner reacts only to events:
  `run.started`, `node.ready`, `node.completed`, `node.failed`,
  `user.command`, `gate.decided`, `timer.fired`. All state changes happen in
  one DB transaction together with enqueuing the follow-up events.
- **D2 — Node executor trait.** Each node kind implements
  `start()` (may finish synchronously or return `Pending`) and receives its
  completion later through an event. Long nodes (agents) never hold a task;
  waits are rows.
- **D3 — Modes per run.** `auto`: follow edges immediately. `step`: before
  starting any node, set node status `awaiting_continue` and run status
  `waiting_input`, emit a notification. Breakpoints (`break_before`) apply in
  auto mode too. Step mode = "breakpoint on every node".
- **D4 — Re-run creates a new attempt.** `node_runs` is keyed by
  `(run_id, node_key, attempt)`; nothing is overwritten. A re-run may carry a
  prompt override (stored on the attempt) or point at a new role version.
- **D5 — Join semantics.** `join` counts completed inbound *branch tokens*
  for the current traversal. `all` waits for every branch; any branch failing
  routes `fail` once all have settled (no orphan branches). `any` cancels
  remaining branches.
- **D6 — Cancel is cooperative.** Cancel marks the run `cancelling`, sends
  interrupts to active agent threads, and finishes as `cancelled` when all
  node executors report back (with a timeout that force-closes threads).
- **D7 — Run-level budgets.** Sum of child token/cost usage per run; hitting
  `max_cost_usd` or `max_wall_clock` pauses the run (not fail) and notifies.

## Technical requirements

### Schema (migration 0004)

```sql
CREATE TABLE runs (
  run_id TEXT PRIMARY KEY,
  def_id TEXT NOT NULL, def_version INTEGER NOT NULL,
  title TEXT NOT NULL DEFAULT '',
  mode TEXT NOT NULL DEFAULT 'auto',        -- auto|step
  status TEXT NOT NULL,  -- pending|running|waiting_input|paused|cancelling|succeeded|failed|escalated|cancelled
  input_json TEXT NOT NULL DEFAULT '{}',
  settings_json TEXT NOT NULL DEFAULT '{}', -- overrides: budgets, evolve, notify
  created_by TEXT NOT NULL,                 -- user/channel identity
  cost_usd REAL NOT NULL DEFAULT 0, tokens INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, finished_at INTEGER
);
CREATE TABLE node_runs (
  run_id TEXT NOT NULL, node_key TEXT NOT NULL, attempt INTEGER NOT NULL,
  branch_id TEXT NOT NULL DEFAULT 'main',   -- split/foreach token
  status TEXT NOT NULL,  -- awaiting_continue|ready|running|succeeded|failed|skipped|cancelled
  port TEXT,                                -- chosen output port
  input_json TEXT, output_json TEXT,
  prompt_override TEXT, role_version INTEGER,
  thread_id TEXT,                           -- agent thread if any
  error TEXT, started_at INTEGER, finished_at INTEGER,
  PRIMARY KEY (run_id, node_key, branch_id, attempt)
);
CREATE TABLE edge_traversals (
  run_id TEXT NOT NULL, edge_id TEXT NOT NULL, branch_id TEXT NOT NULL,
  count INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (run_id, edge_id, branch_id)
);
```

Old `workflow_runs` rows are migrated read-only into `runs` with
`def_id = 'legacy-app'|'legacy-service'` (T04).

### Executor contract

```rust
#[async_trait]
pub trait NodeExecutor {
    fn kind(&self) -> &'static str;
    async fn start(&self, nr: &NodeRun, ctx: &RunCtx) -> Result<StartOutcome>;
}
pub enum StartOutcome {
    Completed { port: String, output: serde_json::Value },
    Pending,                       // completion arrives as node.completed event
}
```

### Commands (control socket, CLI, channels)

`run start <def> [--input file|json] [--mode step|auto]`, `run status <id>`,
`run continue <id> [node]`, `run rerun <id> <node> [--prompt-file f]
[--role-version n]`, `run skip <id> <node> --port <p>`,
`run mode <id> step|auto`, `run cancel <id>`, `run graph <id>` (ASCII view
with node statuses), `run logs <id> <node>`.

## Implementation plan

1. Schema + `src/workflow/runner.rs` state machine (pure functions:
   `(state, event) -> (state', effects)`) — unit-testable without agents.
2. Edge routing + traversal guards + `on_exhausted`.
3. `split`, `foreach`, `join` with branch tokens.
4. Step mode + breakpoints + `continue`/`rerun`/`skip`.
5. Built-in executors: `start`, `condition`, `notify` (stub until T12),
   `end`, and a `command` stub (full in T04). `agent` stub that completes from
   a fake for tests (real in T05).
6. Budgets aggregation from `message_usage` by thread → run.
7. CLI + ASCII `run graph`.

## Acceptance tests

- Linear graph in auto mode completes with one event per transition.
- Step mode: run stops before every node; `continue` advances exactly one.
- `rerun` with prompt override creates attempt 2, attempt 1 untouched.
- Rework cycle: `qa.fail → engineer` traverses 3 times then routes to
  `on_exhausted` (escalate) and notifies.
- `foreach` over 5 items with `join all`: 5 branches run with concurrency cap,
  one failing → join emits `fail` after all settle.
- Kill the daemon mid-run → restart continues from the same node, no node
  re-executed that had already completed.
- Pause while two branches run → no new nodes start; resume continues both.

## Risks / open questions

- Concurrency between branches touching the same files → T07 worktrees.
- Deciding what "rerun from here" means downstream: v1 reruns only that node;
  downstream nodes rerun when you `continue`.
