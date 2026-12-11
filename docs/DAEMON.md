# Ember daemon (T01 slice 4)

`ember daemon` runs Ember's durable event queue as a long-lived process. It
owns the database, the Infinity agent system and the queue; every "something
happened" is a row in `events`, and a dispatcher tick is the only thing that
advances work (`docs/tasks/T01-daemon-event-queue.md`).

Slices 1–3 shipped the migrations, the event store and the dispatcher. This
slice ships the process around them: single-instance lock, runtime split,
structured logs, foreground CLI loop, graceful shutdown, and the deploy units.

## Running it

```sh
ember daemon                 # foreground loop (same as --foreground)
EMBER_DATA_DIR=/srv/ember ember daemon --foreground
```

There is **no double-fork**: systemd, Docker and Kubernetes own backgrounding.
The process runs in the foreground, logs to the journal/stderr and to
`<data-dir>/logs/daemon.log`, and stops on SIGTERM or SIGINT.

`deploy/ember.service` is a systemd *user* unit (`Type=simple`,
`KillSignal=SIGTERM`, `TimeoutStopSec=40`, `Restart=on-failure`).
`deploy/docker-entrypoint.sh` is the container PID 1 (`exec`, so signals reach
the daemon); the `daemon` stage in the `Dockerfile` wires both together.

## One instance per data dir

The daemon takes an advisory `flock(LOCK_EX | LOCK_NB)` on
`<data-dir>/ember.lock` **before** the database is opened.

* Flock — not the file's existence — decides liveness: the kernel drops the
  lock when the descriptor closes, including on `SIGKILL`, so a stale lock
  file never blocks a restart.
* A second instance exits non-zero with
  `ember daemon: another ember daemon is already running for this data dir (pid N)`.
* `daemon_state.instance_pid` / `instance_started_at` are informational only.

## Runtime split (D2)

Infinity's system is `!Send` and only runs on a tokio `LocalSet`. The daemon
therefore has two runtimes in one process:

| Thread | Runtime | Owns |
| --- | --- | --- |
| `ember-daemon-io` (multi-threaded, 2 workers) | `tokio::runtime::Runtime` | dispatcher ticks, handlers, signals, logging |
| `ember-daemon-engine` (dedicated OS thread) | current-thread runtime + `LocalSet` | the `Session`: stores, provider registry, Infinity system, budget supervisor, stop-child task |

They communicate only over `mpsc`/oneshot channels; nothing `!Send` crosses a
thread boundary.

## Shutdown and recovery

1. SIGTERM/SIGINT → stop claiming new events.
2. Any tick already in flight gets up to `EMBER_DAEMON_DRAIN_SECS` (default
   30 s) to finish; completed events are persisted as usual.
3. If the budget expires, the tick is abandoned: its claimed rows keep their
   `lease_until` and stay `claimed` — never marked `done`, never artificially
   retried. The log records `daemon.drain.timeout` and the process exits 0.
4. The engine stops the session, the lock is released.

On the next start the dispatcher's startup reclaim returns every expired
claim to `pending` **before** the first claim (`startup.reclaim` in the log),
so at-least-once delivery plus idempotent handlers means one effect
(`tests/t01_daemon.rs::sigkill_claim_is_reclaimed_and_effect_runs_once`).

## Logs

JSON lines in `<data-dir>/logs/daemon.log`, one object per line:
`{"ts":…,"level":"info","event":"dispatch.tick","claimed":3,…}`.

Rotation is bounded: when a line would exceed `EMBER_DAEMON_LOG_MAX_BYTES`
(default 4 MiB) the file becomes `daemon.log.1`, older files shift, and at
most `EMBER_DAEMON_LOG_BACKUPS` (default 3) rotated files are kept.

**Never logged:** event payloads, prompts, message bodies, credentials. Call
sites pass identifiers, counters and static outcome words only; values are
reduced to a single JSON-safe line so a crafted value cannot forge a record.

## Configuration

| Variable | Default | Meaning |
| --- | --- | --- |
| `EMBER_DATA_DIR` | `~/.ember` | data dir; lock, db, `logs/` live here |
| `EMBER_DB` | `<data-dir>/ember.db` | database override |
| `EMBER_DAEMON_DRAIN_SECS` | `30` | SIGTERM drain budget |
| `EMBER_DAEMON_LOG_MAX_BYTES` | `4194304` | rotation threshold |
| `EMBER_DAEMON_LOG_BACKUPS` | `3` | rotated files kept |
| `EMBER_DISPATCH_CONCURRENCY` | `4` | handlers in flight per tick |
| `EMBER_EVENT_LEASE_SECS` | `300` | claim lease (reclaim after a crash) |
| `EMBER_EVENT_MAX_ATTEMPTS` | `5` | retries before `dead` |

## Not in this slice

Control socket (#24), HTTP ingress listener (#26), the `runs` table (#28) and
the `ember status/pause/resume/events` client commands are later T01 slices.
Slice 4 registers no event handlers yet — handlers arrive with slices 5–7 and
T02/T03 — so events of unregistered kinds follow the dispatcher's existing
contract (`failed` with `last_error = "no handler registered for kind …"`).

## Verification

```sh
cargo test --locked --test t01_daemon          # six subprocess acceptance tests
cargo test --locked --lib daemon::             # lock/runtime/log/daemon units
EMBER_CI_MODE=native ./scripts/ci.sh --full
```
