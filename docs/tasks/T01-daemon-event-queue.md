# T01 — Daemon, schema migrations and durable event queue

- **Milestone:** M1 Core · **Depends on:** — · **Blocks:** T02, T03, T08, T12, T15
- **Size:** L

> **Status — Slice 1 (migrations framework) DONE.** Delivered in
> T00 Q4 as `src/migrate.rs` with embedded numbered migrations
> `src/migrations/0001_initial_schema.sql`,
> `0002_memory_append_only.sql`, `0003_legacy_columns.sql`,
> applied transactionally on open and recorded in
> `schema_migrations(version, applied_at, checksum)` (checksum
> mismatch or a newer-than-supported version refuses to start).
> Covered by the `migrate` unit tests (fresh-DB shape + re-run
> idempotence, legacy P0–P4 DB migrated in place, tampered
> checksum, future version, version-3 conditional columns).
> **Do not build a second migration system** — future schema
> changes extend `src/migrate.rs` / `src/migrations/` (new
> numbered migration; conditional `ADD COLUMN` is allowlisted
> only to version 3, see `src/migrations/README.md`).
> **Slice 2 (event store) DONE.** Migration
> `0004_daemon_event_queue.sql` adds `events` (incl. `claimed_at`
> per D4, alongside `lease_until`; `run_id` with no FK — `runs` is
> T03) and `daemon_state`, with `idx_events_ready` /
> `idx_events_run`; all timestamps are unix epoch seconds, matching
> `store::now_unix`. The store API lives in `src/store/events.rs`
> (re-exported from `src/store/mod.rs`), on the same `Db`/WAL/typed
> errors as the job ledger: `enqueue_event` (`Inserted`/`Duplicate`
> on `dedup_key UNIQUE`), one-transaction `claim_batch`
> (`UPDATE … RETURNING`, due `pending` only, stamps
> `claimed_at`/`lease_until`), `complete_event`, `retry_event`
> (dead at `max_attempts`), `fail_event`, `reclaim_expired_leases`,
> plus the pure backoff/setting helpers
> (`min(2^attempt × 5s, 10min)`, `EMBER_EVENT_LEASE_SECS` default
> 300, `EMBER_EVENT_MAX_ATTEMPTS` default 5). Status transitions are
> documented on the module; covered by the `store::tests` event
> tests and the 0004 cases in the `migrate` tests (fresh shape,
> pre-0004 DB migrated in place).
> **Slice 3 (dispatcher) DONE.** `src/dispatcher.rs`: a
> `kind`-keyed `HandlerRegistry` of `EventHandler`s and a
> `Dispatcher` whose `tick(now)` reclaims expired leases, claims a
> batch after filtering paused runs,
> and runs the rest with bounded concurrency
> (`EMBER_DISPATCH_CONCURRENCY`, default 4), applying
> `Done`/`Retry`/`Fail` outcomes (plus handler errors and
> unregistered kinds) to the store. Both loops use coalescing hints shared
> by `Db` clones after local commits and resumes. Full batches and completed
> handlers yield and recheck. The fallback poll (250 ms by default) still
> discovers independent writers, future rows and expired leases. Fatal tick
> errors stop dispatch; transition or retry-inspection errors are reported
> and delay the next tick by at least one second or the configured interval,
> whichever is longer. Only shutdown interrupts this backoff; outstanding
> leases remain recoverable. Global pause is the `global_paused`
> daemon_state key; run pause is recorded as `run_paused:<run_id>`
> keys until T03's `runs.status` lands behind the same store
> helpers. Covered by the `dispatcher` unit tests.
> **Slices 4–7 are DONE** (below). **T01 is complete**; the `runs` table
> itself remains T03 work.
> **Slice 4 (daemon process) DONE.** `ember daemon` runs the existing
> dispatcher in the foreground: `src/daemon/mod.rs` (lock → log → db →
> engine → tick loop, SIGTERM/SIGINT drain), `src/daemon/lock.rs`
> (flock on `<data-dir>/ember.lock` held for the process lifetime,
> `daemon_state.instance_pid`/`instance_started_at` informational),
> `src/daemon/runtime.rs` (D2 split: multi-thread I/O runtime + one
> dedicated OS thread with a current-thread runtime + `LocalSet` that
> constructs and uses the Infinity `Session`; `mpsc` only),
> `src/daemon/logging.rs` (JSON lines, bounded rotation, never payloads)
> and `src/cli/daemon_cmd.rs` (thin CLI; no double-fork — service
> managers own backgrounding). The flock wrapper lives in
> `src/sys/process.rs` (the only `unsafe` home). Drain is
> `EMBER_DAEMON_DRAIN_SECS` (30 s): an in-flight tick is abandoned at the
> deadline and its claims keep their leases, so the next start's
> `startup.reclaim` recovers them (at-least-once + idempotent handlers).
> Ops: `deploy/ember.service`, `deploy/docker-entrypoint.sh`, Dockerfile
> `daemon` stage, `docs/DAEMON.md`. Covered by the `daemon::` unit tests
> and `tests/t01_daemon.rs` (real subprocesses: flock refusal, SIGKILL
> reclaim + single effect, SIGTERM drain, drain-timeout recoverability,
> startup reclaim ordering, log rotation without secrets). At slice 4
> there were no handler kinds yet and no control socket or listener;
> those landed in slices 5–7 below. The `runs` table remained T02/T03 work.
> **Slice 5 (control socket + CLI) DONE (PR #35).** JSON-Lines wire
> protocol (`src/daemon/protocol.rs`, `v1`), bound only after the flock
> is held (`src/daemon/control.rs`, socket file `0600` — ownership is the
> authentication), commands `status`, `runs.list` (stable empty until
> T03), `run.pause`/`run.resume`, `global.pause`/`global.resume`,
> `events.tail`, `shutdown`; typed error frames and capped connections.
> The operational CLI (`ember status|pause|resume|events`,
> `src/cli/daemon_cmd.rs` + `src/daemon/client.rs`) never opens the
> database — the daemon stays the single writer (D1). Pause keeps D5
> semantics (queue filtering, soft vs `--now`). Covered by
> `tests/t01_control.rs` and the `daemon::control` unit tests.
> **Slice 6 (TUI client mode) DONE (PR #36).** Turn driving extracted
> into an in-process `TuiDriver` (`src/cli/tui_driver.rs`, pure move from
> the TUI host); the daemon session actor (`src/daemon/session.rs`,
> `session_conn.rs`) runs on the D2 thread with a single live driver,
> reconnectable attach, attach-scoped detach and fail-closed stale/missing
> prompt ids, and bound-hash approvals routed only to the requesting
> client. The connection clears its scoped driver once, directly in the
> hub; the detach acknowledgement reports that same operation, not a
> race with an actor command. The socket client (`src/cli/tui_client.rs`) attaches on the
> interactive TTY path only: absent/stale daemon falls back in-process,
> live-but-incompatible fails closed; `--once`/`--resume`/REPL/non-TTY are
> untouched (T7 byte parity). Covered by `tests/t01_tui_client.rs` and
> both `p4-shots.sh` modes in `ci.sh --full`.
> The client watchdog counts from each prompt submission, not the age of
> the connection. A closed event bridge consumes the pending deadline;
> later prompts fail locally without enqueueing a request (#193).
> A timeout retires the stream because a late terminal has no turn ID.
> Pending approvals fail closed. Reconnect to check the outcome before retrying.
> **Interactive history failures (#138).** A live profile switch preserves
> the startup root. If its history write fails, Infinity emits `Info` but
> no `CompletionFinished`. The driver observes the typed store failure so
> the client gets a sanitized `TurnFailed` instead of waiting indefinitely.
> Restart the session before using that invalidated root again. This covers
> the startup root, not a later selection of a different conversation.
> The forced rollback reproduces the symptom; the original stress incident
> had no trace establishing its cause.
> **Slice 7 (ingress merge) DONE (PR #37).** Daemon-hosted HTTP listener
> behind the default-off `http-ingress` cargo feature
> (`src/daemon/ingress.rs`): `ember daemon --http` validates and binds
> before the flock, fails closed without the feature, and serves on its
> own thread drained like the control socket. Authenticated callback and
> telegram deliveries enqueue `webhook.*` events through the tenant-aware
> store enqueue (dedup key = legacy idempotency key; cross-tenant reuse
> conflicts), the legacy `ingress.db` imports at startup before first
> serve (conflicts refuse startup), and `ember-ingress serve` delegates
> to `ember daemon --http` for one compatibility release behind a
> `CallbackRecorder` seam (`src/ingress.rs`). Covered by
> `tests/t01_ingress_daemon.rs` (7 tests) and the `http-ingress` tier in
> `ci.sh --full`.

## Summary

Run Ember as a long-lived background process (`ember daemon`) that owns the
database, the Infinity agent system and a durable event queue. Every
"something happened" (node finished, test failed, user pressed continue,
webhook arrived) becomes an event row; a dispatcher processes events and is
the only thing that advances work. Pause/resume works for one run or globally.

## Context (today)

- Ember only runs while a terminal session is open (`src/main.rs` TUI/REPL or
  `--once`). `--resume` reconciles jobs and exits.
- Infinity's system is `!Send` and runs on a tokio `LocalSet`
  (`src/agent.rs:861`, `src/main.rs:811`, `spawn_local`).
- Schema is created with `CREATE TABLE IF NOT EXISTS` plus ad-hoc rebuilds
  (`src/store.rs:265-470`, `memory_rebuilt` at `:526`). No version table.
  *(Superseded by Slice 1 above: versioned, checksummed migrations now
  exist in `src/migrate.rs`; the line above is the pre-T00 context.)*
- `ember-ingress` is a separate binary with its own DB (`src/ingress.rs`),
  never read by the agent.
- Job ledger already proves the pattern: persist intent → act → mark delivered
  with a dedup id (`src/tools/job.rs`, `tests/p0_restart.rs`).

## Scope

- Versioned schema migrations.
- `events` table + dispatcher with leases, retries, dead-lettering.
- `ember daemon` process: single instance, control socket, graceful shutdown.
- Run-level and global pause/resume (data model + control commands).
- Thin client: TUI/CLI talk to the daemon over the control socket when it runs.
- Ingress folded into the daemon as an optional HTTP listener writing events.

## Out of scope

Workflow semantics (T02/T03), channels (T12), multi-host clustering.

## Design decisions

- **D1 — One process owns the DB writes.** The daemon is the single writer
  for queue state; clients send commands over a Unix domain socket
  (`<data-dir>/ember.sock`, mode 0600). SQLite WAL stays; this avoids
  cross-process lease races. *Rationale:* simple, no locking games.
- **D2 — Two runtimes inside the daemon.** A multi-threaded tokio runtime
  for I/O (socket, HTTP, outbound adapters) and one dedicated OS thread with a
  current-thread runtime + `LocalSet` that owns the Infinity system. They talk
  through `mpsc` channels. *Rationale:* Infinity is `!Send`; isolating it keeps
  everything else free to use normal `Send` code.
- **D3 — At-least-once events, idempotent handlers.** Each event has a
  `dedup_key UNIQUE`; handlers must be safe to repeat (check "already done"
  first). *Rationale:* exactly-once is impossible across crashes; the job
  ledger already uses this pattern successfully.
- **D4 — Leases, not locks.** Dispatcher claims an event by setting
  `claimed_at` + `lease_until`. Expired leases are reclaimed at startup and on
  a timer. Max attempts → `dead` + operator notification.
- **D5 — Pause is a filter, not a kill.** `runs.status = 'paused'` makes the
  dispatcher skip that run's events. Two strengths: `pause` (soft: let the
  in-flight agent finish its current tool call, then interrupt via
  `Session::request_interrupt` and persist) and `pause --now` (hard: interrupt
  immediately; the node is retried from its last persisted message on resume).
- **D6 — Migrations are numbered SQL files embedded with `include_str!`,**
  applied in a transaction, recorded in `schema_migrations(version, applied_at,
  checksum)`. Migration 0001 = current schema verbatim (no-op on existing DBs).
- **D7 — Ingress becomes a module of the daemon** (feature flag
  `http-ingress`). The `ember-ingress` binary stays for one release as a
  wrapper; callback ledger rows move into the main DB as events.

## Technical requirements

### Schema (migration 0002 on the card; shipped as 0004 — see Status)

```sql
CREATE TABLE events (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  run_id        TEXT,                 -- NULL for global/system events
  kind          TEXT NOT NULL,        -- e.g. node.completed, user.command, webhook.github
  payload_json  TEXT NOT NULL,
  dedup_key     TEXT NOT NULL UNIQUE,
  status        TEXT NOT NULL,        -- pending|claimed|done|failed|dead
  attempts      INTEGER NOT NULL DEFAULT 0,
  max_attempts  INTEGER NOT NULL DEFAULT 5,
  available_at  INTEGER NOT NULL,     -- for backoff / scheduled events
  claimed_at    INTEGER,              -- set with lease_until on claim (D4)
  lease_until   INTEGER,
  last_error    TEXT,
  created_at    INTEGER NOT NULL,
  done_at       INTEGER
);
CREATE INDEX idx_events_ready ON events(status, available_at);
CREATE INDEX idx_events_run ON events(run_id, status);

CREATE TABLE daemon_state (key TEXT PRIMARY KEY, value TEXT NOT NULL);
-- keys: global_paused, instance_pid, instance_started_at
```

`runs` table itself is defined in T03; T01 ships the `run_id` column only.

### Interfaces

```rust
pub trait EventHandler: Send + Sync {
    fn kinds(&self) -> &[&'static str];
    async fn handle(&self, ev: &Event, ctx: &DaemonCtx) -> Result<HandlerOutcome>;
}
pub enum HandlerOutcome { Done, Retry { after_secs: u64, reason: String }, Fail(String) }
pub fn enqueue(db: &Db, ev: NewEvent) -> Result<EnqueueResult>; // New | Duplicate
```

### Control socket protocol

JSON lines, request/response with `id`:
`status`, `runs.list`, `run.pause {run_id, now}`, `run.resume`, `global.pause`,
`global.resume`, `events.tail {run_id?}`, `shutdown`. Authentication = socket
file permissions (owner only).

### CLI

`ember daemon [--foreground] [--http 127.0.0.1:8787]`, `ember status`,
`ember pause [run|--all] [--now]`, `ember resume [run|--all]`,
`ember events [--run ID] [--follow]`. TUI auto-attaches when the socket exists,
falls back to in-process mode otherwise.

### Config

`EMBER_DAEMON_SOCKET`, `EMBER_DISPATCH_CONCURRENCY` (default 4),
`EMBER_EVENT_LEASE_SECS` (default 300), `EMBER_EVENT_MAX_ATTEMPTS` (5),
backoff `min(2^attempt * 5s, 10min)`.

### Ops

systemd user unit + Docker entrypoint (`deploy/`), PID file / single-instance
check (`flock` on `<data-dir>/ember.lock`), structured logs to
`<data-dir>/logs/daemon.log` with rotation.

## Implementation plan

1. **Migrations framework — ✅ DONE (T00 Q4).** `src/migrate.rs`; migration
   0001 = existing DDL (plus 0002 rebuild and 0003 legacy columns);
   tests: fresh DB, existing P0–P4 DB, re-run idempotence, checksum mismatch
   refuses to start. Do not rebuild this; extend it (see Status above).
2. **Event store — ✅ DONE (slice 2).** `src/store/events.rs`
   (not a parallel `src/events.rs`: same `Db` as the job ledger):
   enqueue (dedup), claim batch (one transaction,
   `UPDATE … RETURNING`), complete, retry with backoff,
   dead-letter, reclaim expired leases.
3. **Dispatcher loop — ✅ DONE (slice 3).** `src/dispatcher.rs`.
   Bounded concurrency; skips events whose run is paused
   or when `global_paused`; handler registry by `kind`.
4. **Daemon process — ✅ DONE (slice 4).** Runtime split (D2), lock file,
   signal handling (SIGTERM → stop claiming, wait for in-flight up to 30 s,
   persist, exit).
5. **Control socket + CLI commands — ✅ DONE (slice 5).**
6. **TUI client mode — ✅ DONE (slice 6).** Move session driving behind the
   socket; TUI renders the same `UiEvent`s streamed from the daemon.
   The shared terminal driver skips drawing when the app, terminal size and
   displayed waiting timer are unchanged. Inputs, streamed events, host
   snapshots and approval prompts still trigger a draw. Input and approval
   polling continue between draws.
7. **Ingress merge — ✅ DONE (slice 7).** Route handlers enqueue `webhook.*`
   events; keep the idempotency semantics (dedup key = old idempotency key).
8. **Docs + deploy units — ✅ DONE.** Slice 4 shipped the systemd/Docker
   units; `docs/DAEMON.md` covers slices 4–7 and this card's status block.

## Acceptance tests

- Enqueue same `dedup_key` twice → one row.
- Kill -9 the daemon while an event is claimed → on restart the lease expires,
  the event is reprocessed once, handler idempotence prevents double effect.
- Paused run: events stay `pending`; resume → processed in `id` order.
- Global pause blocks all runs; `status` reports it.
- Handler returning `Retry` 5 times → `dead`, `last_error` set.
- Two `ember daemon` instances → second exits with a clear error.
- Existing test suites (`p0`–`p4`) still pass against migrated DBs.

## Risks / open questions

- Moving the TUI to client mode touches a lot of `main.rs`; do it after the
  daemon works headless, keep in-process mode as fallback.
- Hard pause mid tool-call can leave a side effect done but unrecorded; tools
  must stay idempotent or approval-gated (already true for write/shell).
