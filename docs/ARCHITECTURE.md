# Ember architecture

## Daemon and workflow execution

The daemon owns the directory lock and serves `ember status`, `events`,
`pause` and `resume` through a private socket. Both TUI drivers support
a skippable splash with ASCII fallback. Fake, once, non-TTY, `NO_COLOR`
and `EMBER_NO_SPLASH=1` paths skip it.

T03 persists node attempts, branch tokens, traversal counts and follow-up
events across restarts. T05 pins role versions at admission. T04 binds
test and reviewer evidence to the snapshot generation and rechecks
action-specific grants at use. Workflow commands expand published
`settings.env_allow` and global grants into a cleared environment and
filter credential-like names. Promotion verifies approved content.

Migration 0020 keeps an event generation across lease handoffs. A stable
event key deduplicates logical work. Each claim carries a separate receipt
for conditional writes. Reclaim invalidates the prior receipt, including
when the new claim starts in the same second. Deferred commands verify
ownership inside the intent and publication transactions. See the
[daemon recovery guide](DAEMON.md#dispatcher-recovery-and-ownership).

T20 stores thread and artifact trust in migration 0019. Sensitive actions
in tainted contexts require fresh interactive approval of the exact call.
Unattended calls are denied. T19 offline evaluations run in CI.

## Module map (`src/`)

| Module | Responsibility |
|---|---|
| `main.rs` | CLI entry: parse args, dispatch modes (`--once`, REPL, TUI host, `--doctor`, `--models`, `workflow`, `update`, `__job-worker`), owns the process runtime. |
| `lib.rs` | Library root + T00 Q2 lint baseline (no `unwrap`/`expect`/`panic` outside tests). |
| `agent/` | Infinity wiring: `Session` (system slot, thread attach-or-launch/resume), per-thread config source (root vs read-only worker toolsets + prompts), turn driving, budget supervisor, child stop path. |
| `store/` | SQLite persistence, split by area (T00 Q5): `mod` (types + `Db::open`), `errors`, `jobs` (job ledger), `scopes`/`threads` (scope accounting + thread lifecycle), `usage`, `memory`, `skills`, `workflow` (workflow tables), `messages` (Infinity conversation/state stores), `tests`. Schema itself is owned by `migrate.rs`. |
| `migrate.rs` + `migrations/*.sql` | Numbered migrations (0001 initial schema verbatim, 0002 memory append-only rebuild, 0003 legacy columns), `schema_migrations` ledger with checksums, transactional apply, refuse-on-mismatch/future. |
| `config.rs` | Env/file configuration, credential resolution (key never logged), data-dir/db-path resolution, budgets. |
| `provider/` | `ModelProvider` implementations: OpenRouter streaming (`openrouter.rs`) and the offline `ScriptedProvider` (`--fake`, test driver). |
| `tools/` | Model tools: `local` (workspace-confined read/list/search/write/edit/shell + worker gate), `job` (delayed-job ledger + detached worker), `subagent` (`stop_child` via control channel), `memory`, `skill`, `workflow` shells. |
| `approver.rs` | Bound approvals: decision binds (tool, args, thread, call id) hash; prompt on `/dev/tty`, audit log, fail-closed without terminal. TUI variant in `tui/approver.rs` (same audit format). |
| `workflow/` | P2 workflow engine: `mod` (runs, evidence gates, approval bound to exact revision, staging-only promotion) + `manifest` (artifact manifest/revision SHA-256 via `sha2`). |
| `ingress.rs` + `bin/ember-ingress.rs` | P3 authenticated ingress on axum: pure `handle()` (auth → tenant → idempotent recording behind the `CallbackRecorder` seam), legacy `CallbackStore`. Since T01 slice 7 the daemon can host the same routes (`daemon/ingress.rs`, `--features http-ingress`) recording `webhook.*` events instead of ledger rows, the legacy ledger imports into the queue at startup, and `ember-ingress` serve mode is a wrapper delegating to `ember daemon --http`. Hand parser `read_request` retained only for the frozen security service. |
| `update.rs` | Self-update: GitHub release selection, SHA-256 verification, tar.gz extraction, atomic install + `--version` smoke check. |
| `backup.rs` | SQLite online backup/restore helpers used by `ember-ingress`. |
| `skills.rs`, `picker.rs` | Skill discovery/frontmatter/hash verification; terminal model picker. |
| `tui/` | Ratatui state machine (`app`), rendering (`render`), events, plain sink, approver slot. Pure `App::update` → effects; host loop in `main.rs`. |
| `sys/` | System-boundary helpers: `env` (child-process env allowlist, Q6), `process` (unix kill/probe/detach wrappers — the only `unsafe` in the crate, Q7). |
| `security*.rs`, `bin/ember-security-service.rs` | P5–P7 security mode. **FROZEN**, compiled only with `--features security` (T00 Q11). |

## Data flow of a turn

```
user prompt ─▶ Session::send_and_drive (agent.rs, LocalSet task)
  ─▶ Infinity router ─▶ ThreadConfigSource::resolve
       root thread: full toolset + default profile prompt (+ skills catalogue,
                    activated skill bodies, scoped memory recall)
       worker:      read/list/search only + default profile worker preamble
  ─▶ provider stream (OpenRouter SSE or ScriptedProvider)
  ─▶ tool calls: worker gate (fail-closed) ─▶ bound approval
       (mutating tools) ─▶ tool execute (workspace-confined;
       shell/job children get allowlisted env, Q6)
  ─▶ tool results appended ─▶ next model round … ─▶ CompletionFinished
  ─▶ usage row + thread stats persisted (store.rs)
  ─▶ UI sink events (plain REPL text or TUI effects)
```

Delayed jobs (`run_delayed_job`) persist dispatch intent first,
spawn a detached `ember __job-worker` process, and deliver the
ledger result back as a tool result with the tool-call id as dedup
id — restart reconciles instead of rerunning (P0 proof).

### One-shot SQLite contention

For a previously initialized, idle database and a single scripted
`--fake --once hello` turn, a continuous competing writer can consume
three SQLite busy waits of 5 seconds each. Startup refreshes the skill
registry once and Infinity 0.2 attempts to ensure the root thread twice.
The history transaction then reads the message order and can fail its
write immediately. The integration test bounds this scenario at 20 seconds
including process overhead. This budget excludes provider calls, tools,
pending jobs, and other turns.

Infinity emits an informational error on a failed history sync and omits
`CompletionFinished`. Non-TUI sessions observe the root commit directly,
stop waiting on failure, and refuse additional prompts against that
session's uncommitted history. The CLI exits with a sanitized diagnostic.
A fresh invocation reloads committed history. Ember does not retry the
turn automatically. Previously dispatched external effects may still
require reconciliation.

## Where state lives

All under the data dir (`EMBER_DATA_DIR`, else `$XDG_DATA_HOME/ember`,
else `~/.ember`):

| Path | Contents |
|---|---|
| `ember.db` | Everything in `store.rs` (conversations, jobs, scopes, memory, skills, agent prompt profiles, workflow runs/evidence/approvals, usage), schema-versioned by `schema_migrations` (see `migrate.rs`). |
| `settings.json` | Provider/model/thread selection (not secrets). |
| `approvals.log` | Bound-approval audit lines. |
| `jobs/*.log` | Detached worker stdout/stderr. |
| `ingress.db` (service) | P3 callback ledger (`ingress_callbacks`, one row per idempotency key) — separate DB, own backup/restore. |
| security DB (feature-gated) | Frozen P5–P7 state under the sibling security root; default builds never open it. Root separation is enforced fail-closed when the `security` feature is on. |

Workflow artifacts/evidence logs live under the workflow store
root chosen per run (snapshots are content-addressed by revision
hash; promotion re-verifies by read-back hash).
