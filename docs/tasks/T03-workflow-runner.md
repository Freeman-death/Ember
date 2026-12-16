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
  `(run_id, node_key, branch_id, attempt)`; nothing is overwritten. A re-run may carry a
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

### Schema (migration 0009)

[Migration 0009](../../src/migrations/0009_workflow_runs.sql) adds three
tables for the event-driven runner.

- `runs` pins a workflow definition and version for the lifetime of the
  run. It stores lifecycle state, mode, input, settings, creator, usage,
  and timestamps. A missing `cost_usd` means no cost was reported.
- `node_runs` stores node state and attempt metadata under
  `(run_id, node_key, branch_id, attempt)`. A rerun appends a new attempt.
- `edge_traversals` stores nonnegative counters per run, edge, and branch.

The node and edge rows must match both the owning run and a graph key in
its pinned version. The `Db` run reads expose typed modes and statuses
and list node attempts and traversal counts in key order.

Existing `workflow_runs` rows stay in their original tables until T04
migrates them read-only into `runs` for `legacy-app` or `legacy-service`.

### Atomic run transitions

Creating a pending run requires a published definition version. The run
and its `run.started` event are committed together. The reducer uses
the version pinned to the run, including after later publication or
archival. Starting creates the first node attempt on the main branch and
queues `node.ready` in the same transaction. Readiness and settlement
update the exact node, branch and attempt. Reapplying an event leaves
completed transitions and their timestamps untouched.

### Output-port routing and traversal guards

The reducer resolves the reported port against the pinned node's declared
ports. An exact edge takes priority over the `default` fallback. An
operational `node.failed` event uses the node's declared `fail` port when
available. An operational failure without that port finishes the run as
failed. An invalid completion port leaves the attempt and run unchanged.

Each regular traversal increments the selected edge counter for the run and
branch. A guarded edge admits exactly `max_traversals` regular traversals.
Later visits route to `on_exhausted` with the count held at the limit.
Routing creates the next attempt for the target node on the same branch and
passes the preceding completion output as its input. The source settlement,
counter, next attempt and `node.ready` event commit together.

An `end` node reports completion with an empty port. Its configured outcome
then sets the run's terminal status and finish time. An escalated outcome
also commits one durable `run.escalated` event. Channel delivery belongs to
T12.

### Branches and joins (step 4)

[Migration 0010](../../src/migrations/0010_workflow_branch_tokens.sql)
adds a group per fork attempt and a durable token per branch. Applying
`node.ready` to a fork records its complete plan, including guarded edge
targets and queued inputs, in the same transaction as the first readiness
events. A new visit gets a fresh group. Replaying a committed event cannot
create more branches.

- `split` takes every outgoing edge in edge-ID order, including repeated
  port labels. Each branch gets the fork input. Paths must identify a
  single first join. A direct edge to it settles without an executor.
- `foreach` resolves a list from `{{run.input.tasks}}` or a predecessor
  such as `{{nodes.plan.output.tasks}}`. Each item becomes the raw JSON
  input of its own branch in list order. The `done` edge targets the join
  and contributes no extra token. The parent traverses the `item` edge
  once per nonempty list. Branch-internal edges have separate counters.
- The group pins a positive integer `max_concurrency` from run settings,
  then definition settings, falling back to dispatcher concurrency.
  Ready and running branches occupy slots through intermediate nodes.
  A settlement admits the next pending token in order.
- `all` waits for every token. A failed attempt, a `fail` port or an
  unsuccessful terminal outcome marks the branch failed. `any` uses the
  first settlement and `n` the first n settlements. Any failure among the
  counted tokens selects `fail`. Empty `all` succeeds. An impossible
  quorum fails.
- After a decision, pending and ready leftovers are cancelled immediately.
  Each running executor gets one durable `node.cancel_requested` event.
  The daemon or a racing result acknowledges cancellation. Only then,
  when all tokens have settled, can the parent queue one join attempt.
  Applying its readiness event routes `ok` or `fail` with the group ID
  and ordered branch statuses and outputs. An ordinary main-branch edge
  cannot replay a prior group to release another join.

This slice supports sequential and repeated groups. Nested forks and
ambiguous joins are rejected.

### Modes and controls (step 5)

[Migration 0011](../../src/migrations/0011_workflow_controls.sql) records
command receipts, rerun lineage and the reason each attempt is held.
The reducer accepts trusted `user.command` queue rows scoped by the row's
run ID. State, receipt and follow-up events commit together. A replay of
the same row cannot release a second token. The [socket and CLI](../DAEMON.md#workflow-runs) use this same reducer.

- In step mode every attempt waits before starting. In auto mode a
  `break_before` node still waits. A held attempt has status
  `awaiting_continue` and emits `node.awaiting_continue`. The run displays
  `waiting_input` while any attempt waits. Other branches can still settle.
- `{"command":"continue"}` starts one held attempt in insertion order.
  Optional `node_key` and `branch_id` select a specific attempt. When
  several branches have the same named node, specify the branch.
- `{"command":"mode","mode":"step"}` holds unstarted work. Switching to
  `auto` releases only step holds. Breakpoints and rerun boundaries
  still require an explicit decision.
- `rerun` takes a `node_key` and optional `branch_id`, `prompt_override`
  and positive `role_version`. It replaces the unstarted successor on
  that branch with a fresh attempt of the selected completed node.
  Earlier attempts keep their inputs, outputs and thread IDs. The new
  attempt inherits the old input and any overrides that were omitted.
  Its successor waits even in auto mode. A running executor cannot be
  replaced, and settled siblings cannot reenter a join.
- `skip` takes a `node_key`, optional `branch_id` and a declared `port`.
  It routes an unstarted node with null output, without calling an
  executor. Gates and branch coordinators cannot be skipped.
- `pause` prevents starts while allowing running work to settle.
  `resume` derives running or waiting state from stored attempts.
  The dispatcher keeps readiness pending during pause.
- `cancel` cancels held, ready and pending work and emits one
  `node.cancel_requested` per running attempt, reusing outstanding join
  requests. The run stays `cancelling` until every running executor
  acknowledges cancellation, without routing or refilling slots.

### Built-in executors (issue #28, step 6)

Call `Db::execute_workflow_node` with the run, node, branch and attempt
after admission. The store loads the pinned configuration and calls
[`NodeExecutor::start`](../../src/workflow/executors.rs) without holding
the SQLite lock. It checks eligibility again before committing one
`node.completed` or `node.failed` event. The existing reducer applies
that event and routes the result. Repeating an identical publication
leaves the queue unchanged. A conflicting result aborts the transaction.

Only running attempts on active branches can execute. A held sibling
does not block another branch. Paused runs and cancelling branches
cannot start new work. Split, foreach and join remain coordinated by
the reducer.

- `start` passes the attempt input through `ok`. An `end` passes it
  through the empty port. Its pinned outcome determines the run status.
- `condition` returns a boolean and selects `true` or `false`. The left
  reference reads the run input or the latest successful value from
  the current branch or its parent. A later unsuccessful attempt hides
  an older value. Sibling outputs are never visible. Equality, inequality
  and array membership use literal JSON values without string coercion.
  `exists` distinguishes missing paths from explicit nulls. Other
  comparisons fail on a missing value.
- `notify` passes input through `ok` and records `node.notify_audit` in
  the same transaction. The audit contains only the attempt identity.
  No message is delivered before T12.
- `command`, `agent` and `gate` fail explicitly without executing a
  process, creating a thread or granting approval. T04 and T05 supply
  these implementations. Production never substitutes a fake executor.

The built-ins finish synchronously. The trait reserves `Pending` for
a future executor that owns a durable continuation. The daemon dispatches these executors through the existing queue.

### Daemon dispatch and budgets (issue #28, step 7)

The daemon registers workflow handlers alongside ingress. The lease on
`node.ready` covers admission and publication. Reclaim can finish an
interrupted publication without advancing a completed node. A continue
command commits the selected running attempt's readiness event alongside
its receipt. The built-ins own no external threads. Once cancellation
blocks publication, the daemon can acknowledge the exact attempt
immediately. Interrupts and timeouts for live worker threads belong
with the executor that creates them in T04/T05.

The existing pause and resume socket methods use `runs.status` for
workflows. Legacy IDs retain their daemon-state keys. Global pause
still blocks all claims. Per-run pause permits settlement, commands,
cancellation and audit events. A ready claim caught by pause returns
to pending without spending a retry.

Usage sums provider input and output tokens and reported USD costs
across distinct attempt thread IDs. Missing cost stays null. Run settings
override pinned definition settings per key. `max_wall_clock` is a
nonnegative integer in seconds since run creation, including waits.
`max_cost_usd` is a nonnegative number. Reaching either limit pauses
the run and records `run.budget_paused`. The daemon checks idle runs
once per clock second when polling, and admission and resume recheck
limits transactionally. Resuming under an exhausted limit pauses again.
Notifications remain durable queue records until T12.

### Commands (issue #28, step 8)

The CLI sends one owner-socket request. The daemon pins the highest
published version and commits the new run and start event together.
For controls it records a completed `user.command` event, applies the
command and persists its receipt and follow-ups in one transaction.
A rerun commits a readiness event for its new attempt so a daemon restart
can finish execution. Prompt overrides stay on the attempt and are omitted
from the event tail. The request ID correlates replies. A new submission
is a new command.

`run list`, `run pause <id>`, `run resume <id>`,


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
5. Built-in executors and explicit failures as specified in issue #28 step 6.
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
