# T04 — Port P2 gates, evidence and rework into workflow nodes

- **Milestone:** M1 Core · **Depends on:** T02, T03 · **Blocks:** —
- **Size:** M
- **Status** — Step 1 merged in #108. Step 2 merged in #119. Step 3 merged in #120. Step 4 merged in #121. Step 5 merged in #122. Step 6 merged in #123. Step 7 merged in #127. Step 8 is in progress.

## Step 8 graph parity

Compatibility runs follow the checked v1 definition's approved path
inside the creation transaction. Each run keeps its persisted stage order
on resnapshot or rework. A missing or modified seed aborts creation.
These projections remain read-only to the native runner.

The pilot tests derive executable revisions from both v1 definitions
in disposable databases. They publish a build agent, a confined test
command, a T05 reviewer, bounded failure routes and a revision-bound
action gate. The binary pilot exercises the daemon approval API.
Production databases receive no automatic edits to published definitions.

Run `cargo test --locked --test p2_workflows` for all 20 compatibility
cases, ten graph behaviours and nine additional graph CLI and command
cases. Graph logs preserve the combined stream. If capture or persistence
fails, the runner checks the log identity before removing the rejected
attempt's file. The durable command intent prevents automatic replay.

## Step 7 compatibility commands

For one release, `ember workflow` legacy operations warn on stderr and
keep their synchronous output and exit codes. Use `ember workflow defs`
and `ember run` for native graphs. The definitions CLI is unaffected.

Each compatibility invocation queues and claims one `user.command`
in a single transaction, even without a daemon. The event records the
run and operation. Shell text, paths, approval details and other operands
stay with the invoking process. The handler reads the claimed operation,
executes outside the database lock, then records completion or failure.
A recovered event cannot replay the operation without the original
process. Inspect status before resubmitting an interrupted command.

Publication validates the workflow `env_allow` list. Workflow commands
apply the operator and workflow grants, then exclude secret-looking
names, including prefix matches. See [SECURITY.md](../../SECURITY.md).

## Step 6 reviewer evidence and rework

After a snapshot, an agent with the pinned role `reviewer` gets a verified
private copy. Grant the role read access to inspect it. The seeded role
has no tools and should report failure when inspection is impossible.
At admission the runner pins the revision and generation. Only an `ok`
completion from a different known role passes. A self-review or unknown
producer routes an attempted pass to `fail` even with `independent: false`.
The review exposes its pinned role version and attempt after restart. In-flight reviews may settle during a pause.

Route `fail` or `rejected` to a rework node with `on_exhausted` set to
the escalation destination. Set `max_traversals` explicitly or let draft
creation pin the configured rework limit (default 3). The runner persists
the traversal count across restart. Compatibility runs use persisted stage order.

Set a gate's `action` to `staging_deploy`, `private_preview`, `send`,
`publish`, `dns` or `deploy`. Each requires its own owner approval,
passing tests and independent T05 reviewer evidence for the current
revision. Approval alone performs no action. A trusted host calls
`promote_to_staging` or `create_private_preview` to record intent and
verify the tree before publication under the approval ID. Replay checks
the existing tree. For the remaining actions, `authorize_external_action`
only records authorization. No provider is contacted.

## Step 5 snapshots and gates

Use the same trusted workspace opt-in as step 4. Put a snapshot declaration
inside a node's configuration. For example, a producer can return the
workspace-relative directory of its output.

```json
{"snapshot":{"source":"{{nodes.engineer.output.worktree}}","kind":"git"}}
```

A literal path such as `project` or a single reference to run input or a
visible node output selects the source. The producer can reference its own
output at settlement. Gates use input or upstream values because they
capture before the decision. Set `kind` to `dir` or `git`. When omitted,
Ember selects Git if the selected directory contains a root `.git` entry,
otherwise directory mode. Explicit `dir` copies all files, including any
Git metadata in the selected tree. Invalid Git metadata in Git mode fails closed. Git mode records
`git:<commit>:<SHA-256 manifest>` and copies the working files, including
dirty and untracked content, excluding the repository's root `.git`.
Ember reads the declared HEAD object ID from pinned files, including loose
or packed branch refs. It does not authenticate Git objects. The manifest
binds the actual copied bytes. Keep secrets outside the selected tree.
Linked worktrees with external
Git metadata remain out of scope until T07.

Snapshot publication and routing share a transaction. Each publication
advances the generation, even when the bytes are identical. A gate that
declares a snapshot captures it before asking for approval. To use test
evidence, declare the snapshot on an earlier producer and run the test
before the gate.

```json
{"prompt":"Approve this build?","requires":["test_pass","review_pass"],"independent":true}
```

A gate requires a current artifact. The optional `requires` list defaults
to empty. Missing, failed or superseded evidence routes to `rejected`
without a prompt. Each contributing node and branch must have passing
current evidence. A successful sibling cannot mask a failed branch.
Independent review is on by default. Both pinned roles
must be known and different unless the workflow sets `independent` to
false. The review actor's display name never establishes independence.
The trusted host can record review evidence outside T05 reviewer jobs. See step 6 for automatic reviewer evidence.

Use `ember run approvals` to inspect the revision, generation, prompt and
attempt. Use `ember run decide REQUEST_ID allow` or replace `allow` with
`deny`. The owner socket resolves the stored request. A decision cannot
be reused for another attempt. Ember rechecks requirements at decision
time and again before taking the approved edge.

## Step 4 command nodes

The daemon operator opts in with `EMBER_WORKFLOW_COMMANDS=1` after
reviewing the workflows (see [SECURITY.md](../../SECURITY.md)).
Embedded hosts supply both directory handles through
`Db::with_command_workspace`. Without this setup command nodes fail closed.

For example, set `settings.env_allow` to `["CARGO_HOME","RUSTUP_HOME"]`
on the workflow definition. A command node can then use this configuration:

```json
{"command":"cargo test --locked","timeout_secs":600,"evidence":"test"}
```

Plain commands start in the host workspace. Test evidence requires a
current artifact. Ember verifies a disposable copy against its SHA-256
manifest and runs the command there. Build products in the copy disappear
afterward. Only the pinned run, node, branch and attempt can record the
result, and a new snapshot invalidates it even with identical contents.
See step 5 for snapshot declarations and gate evaluation.

Exit zero selects `ok`. Other exits select `fail`. The next node receives
only `exit_code`, `log_path` relative to the data directory and `tail`.
The main branch uses `runs/<run>/<node>/<attempt>.log`. Parallel branches
append a SHA-256 digest of the branch ID before the extension, so equal
attempt numbers never overwrite one another. Ember hashes the combined
stdout and stderr log, including a diagnostic on timeout. The completion
event retains the digest outside the downstream output. The tail contains
up to 50 lines from the final 8192 bytes, replacing invalid UTF-8. The
first line can be partial. A positive node timeout can shorten the host
limit (`EMBER_WORKFLOW_TEST_TIMEOUT_SECS`, default 1800 seconds).

A durable start record precedes shell execution. If recovery finds an
intent without a result it fails the attempt instead of repeating possible
side effects. Inspect the log and workspace before requesting a new attempt.
The manifest covers file paths, sizes and hashes. Keep snapshot storage
private because file modes are trusted metadata. Process-group cleanup
covers ordinary children. A program that creates a separate session can
escape it, and an uncatchable daemon kill can leave children alive.

## Step 3 evidence model

The issue’s numbered execution plan governs step order. Each snapshot starts
a new generation, including when its content hash matches a prior snapshot.
Migration 0018 preserves existing decisions at upgrade. Subsequent snapshots
record the last evidence and approval IDs in the same transaction. Only
later records matching the current hash can authorize work. History remains
visible through the list APIs and legacy `approval_for` lookup.

The graph host pins evidence to a run, node, branch and attempt. It reads
the role from the active attempt and rejects writes after a retry or new
snapshot. See step 6 for trusted reviewer completions.

## Step 2 compatibility

Migration 0017 projects legacy app and service histories into graph runs.
The current artifact lives in a one-to-one `run_artifacts` extension to
avoid rebuilding the graph's dependent tables. Branch `main`, attempt 1
represents each existing stage. Legacy actor names never confer T05 roles.

The legacy CLI still owns these runs. Nonterminal histories appear paused
in graph inspection. Creating or updating one through the legacy API updates
its graph records in the same transaction without enqueueing work. Graph
commands and daemon resume cannot advance those records.

If a user owns a seed name, Ember creates a separate `ember-p2-app` or
`ember-p2-service` definition when needed. Unresolvable name conflicts,
duplicate run IDs or orphaned evidence stop the transaction. Back up the
database and resolve conflicting identities before retrying. No existing
definition or historical decision is overwritten.

## Summary

Keep the best part of P2 — revision-bound evidence, independent review,
approvals that go stale when code changes, bounded rework — but express it as
reusable node behaviours inside generic graphs, then delete the hardcoded
`app`/`service` templates.

## Context (today)

`src/workflow.rs`: `snapshot_artifact`, `run_test_evidence`,
`record_review_evidence`, `gates_pass`, `approve`, `promote_to_staging`,
`authorize_external_action`; tables `workflow_evidence`,
`workflow_approvals`, `workflow_rework`, `staging_deployments`,
`workflow_external_actions`. Tests: `tests/p2_workflows.rs` (20 original tests).

## Scope

Map each P2 concept to node features; migrate data; keep the tests' intent.

## Design decisions

- **D1 — Artifacts become a run-level concept.** Any node can declare
  `snapshot: { source: "{{nodes.engineer.output.worktree}}" }`; the snapshot
  (SHA-256 manifest, immutable copy) is recorded as the run's *current
  revision*. For git-based work (T07) the revision is the commit SHA plus a
  tree hash; directory snapshots stay for non-git artifacts (designs, docs).
- **D2 — Evidence is produced by `command` nodes and agent completions.**
  A `command` node with `evidence: test` records command, exit code, log path,
  log hash bound to the current revision. An agent node with role kind
  `reviewer` records review evidence via its structured completion
  (`complete_node`, T05).
- **D3 — Gates read evidence.** A `gate` node config may require
  `requires: [test_pass, review_pass]` for the current revision; missing or
  failed evidence makes the gate route `rejected` automatically (no human
  prompt). Approvals bind the revision hash exactly as P2.
- **D4 — Independence rule generalised.** Review evidence must come from a
  different *role* than the role that produced the revision
  (`node_runs.role` of the last snapshot). Configurable per gate.
- **D5 — Rework cap = guarded edge** (T02 D4). The P2 env var becomes the
  default `max_traversals`.
- **D6 — External actions stay records-first.** `send/publish/dns/deploy`
  nodes need their own approval gate; real effects come from tools (T08/T11)
  that check for a matching approval row before acting.

## Technical requirements

- New columns: `workflow_evidence.node_key`, `.attempt`, `.role`;
  `workflow_approvals.node_key`. Reuse tables, add `run_id` FK to `runs`.
- Workflow command nodes take a per-workflow `env_allow` list,
  merged with the global `EMBER_SHELL_ENV_ALLOW` allowlist, and
  the union is what the command inherits (T00b A3 requirement,
  carried from the previous repo placeholder card; see
  `SECURITY.md`, "Child-process environment allowlist").
- `command` executor: `sh -c` in the node's workspace (worktree), timeout,
  output to `<data-dir>/runs/<run>/<node>/<attempt>.log`, log hash, port
  `ok` iff exit 0. Output for the next node: `{exit_code, log_path,
  tail: last 50 lines}` — never the full log (token budget).
- Legacy migration: existing `workflow_runs` → `runs` (status mapped),
  stages → `node_runs`; definitions `legacy-app` v1 / `legacy-service` v1
  seeded by T02.
- `ember workflow <old cmds>` keep working for one release as thin wrappers
  that enqueue `user.command` events; print a deprecation notice.

## Implementation plan

1. Extract snapshot/evidence/approval functions into `src/workflow/evidence.rs`
   keyed by `(run_id, node_key, attempt)`.
2. Implement `command` executor + evidence option.
3. Implement gate `requires` + revision-bound approval.
4. Data migration + legacy wrappers.
5. Rewrite `tests/p2_workflows.rs` against the `legacy-app` definition
   (same 10 behaviours) and remove `stage_template()`.

## Acceptance tests

All 10 P2 behaviours pass via the graph runner: stale approval after
re-snapshot; failed test blocks gate; self-review rejected; rework cap
escalates; promotion copies only the approved revision and verifies by hash.

## Snapshot scope

Repository detection uses the selected source root. It never searches
parent directories outside that capability.
