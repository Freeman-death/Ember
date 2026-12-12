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
| `EMBER_DAEMON_SOCKET` | `<data-dir>/ember.sock` | control socket path override |
| `EMBER_DAEMON_DRAIN_SECS` | `30` | SIGTERM drain budget |
| `EMBER_DAEMON_LOG_MAX_BYTES` | `4194304` | rotation threshold |
| `EMBER_DAEMON_LOG_BACKUPS` | `3` | rotated files kept |
| `EMBER_DISPATCH_CONCURRENCY` | `4` | handlers in flight per tick |
| `EMBER_EVENT_LEASE_SECS` | `300` | claim lease (reclaim after a crash) |
| `EMBER_EVENT_MAX_ATTEMPTS` | `5` | retries before `dead` |

## Control socket and operational commands (T01 slice 5)

The daemon is the single writer of queue state, so operational commands do
not open the database: they talk to the daemon over a Unix domain socket.

* Path: `<data-dir>/ember.sock`, overridable with `EMBER_DAEMON_SOCKET`.
  The file is `chmod 0600` after bind; **ownership is the authentication**
  (no token/password in the payload), so a non-owner cannot connect. It is
  bound only after the instance flock is held, so any pre-existing socket
  file is stale and safe to replace; only the socket this process bound
  (matched by device + inode) is removed on exit.
* Framing: JSON Lines — one JSON object per `\n`-terminated line, e.g.
  `printf '{"v":1,"id":"a1","cmd":"status"}\n' | nc -U <data-dir>/ember.sock`.
  Every request carries `v` (protocol version, currently 1) and a
  caller-supplied `id`, echoed verbatim on every response/stream frame for
  that request. Request lines are bounded (64 KiB) and connections are
  capped; malformed, oversized and version-mismatched lines get typed
  `error` frames (`bad_request`, `payload_too_large`, `version_mismatch`)
  and the connection stays usable.
* Commands: `status`, `runs.list` (stable `{"runs": []}` until the `runs`
  table lands in #28), `run.pause {run_id, now}`, `run.resume {run_id}`,
  `global.pause`, `global.resume`, `events.tail {run_id?, follow}`,
  `shutdown`.
* CLI: `ember status`, `ember pause [<run>|--all] [--now]`,
  `ember resume [<run>|--all]`, `ember events [--run <id>] [--follow]`.
  `ember daemon --http <host:port>` binds the daemon-hosted ingress
  listener (T01 slice 7, #26; requires a `--features http-ingress`
  build plus `EMBER_INGRESS_TOKEN`, and fails closed without the
  feature). Authenticated `POST /v1/callbacks` / `POST
  /v1/telegram/webhook` deliveries enqueue `webhook.callback` /
  `webhook.telegram` events (dedup key = the legacy idempotency key,
  tenant in the payload); `GET /v1/callbacks` lists them; any legacy
  `ingress.db` is imported into the event queue at startup. The
  standalone `ember-ingress` binary is a wrapper that delegates
  serve mode to `ember daemon --http` for one compatibility release.
  First-token dispatch means
  `ember --once "status of this repo"` still treats the text as a prompt.
* Pause semantics (D5): pause is queue filtering (`run_paused:<run_id>` /
  `global_paused`), never an event status `paused` — paused events stay
  `pending` and resume keeps `(available_at, id)` ordering. A soft pause
  lets the in-flight tool call finish, then interrupts; `pause --now`
  interrupts immediately and persists the interruption.
* `events --follow`: streams `stream` frames under one request `id` as new
  rows appear, then an `end` frame on daemon shutdown. Disconnecting the
  client ends that stream only; the daemon keeps serving. A non-`--follow`
  tail is a single `events.tail` reply.
* Errors: no daemon listening (missing/refused socket) reports
  `no daemon is running (start one with 'ember daemon')`; a daemon speaking
  an unsupported protocol version reports the mismatch and asks for an
  upgrade of one side — the two are never conflated.

## Not in this slice

The `runs` table (#28) is later T01 work. Slice 7 registers only the
acknowledge-only `webhook.*` handler (channel consumption is T12);
events of other unregistered kinds follow the dispatcher's existing
contract (`failed` with `last_error = "no handler registered for kind …"`).

## Verification

```sh
cargo test --locked --test t01_daemon          # six subprocess acceptance tests
cargo test --locked --test t01_control         # control-socket round-trip acceptance tests
cargo test --locked --features http-ingress --test t01_ingress_daemon  # slice-7 ingress acceptance
cargo test --locked --lib daemon::             # lock/runtime/log/daemon units
EMBER_CI_MODE=native ./scripts/ci.sh --full
```
