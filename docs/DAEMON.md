# Ember daemon (T01 slices 4–7)

`ember daemon` runs Ember's durable event queue as a long-lived process. It
owns the database, the Infinity agent system and the queue; every "something
happened" is a row in `events`, and a dispatcher tick is the only thing that
advances work (`docs/tasks/T01-daemon-event-queue.md`).

Slices 1–3 shipped the migrations, the event store and the dispatcher. Slices
4–7 ship the process around them: single-instance lock, runtime split,
structured logs, foreground CLI loop, graceful shutdown and deploy units (4);
the control socket and operational CLI (5); TUI client mode over that socket
(6); and the daemon-hosted HTTP ingress listener (7).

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

Use the current process's `daemon.start` log entry as the signal readiness
boundary. The control socket is bound earlier. During initialization before
signal registration, OS termination can leave a stale socket. The next
daemon checks the instance lock before replacing it.

The dispatcher checks for pending shutdown before polling each new tick,
including after startup lease recovery. A control request stays pending
even between listeners. Synchronous SQLite work inside a running tick
can delay observation until the dispatcher yields.

1. Once the dispatcher observes SIGTERM, SIGINT or a control socket
   `shutdown` request, it starts no new ticks. A tick already running
   can still finish claiming its batch.
2. Any tick already in flight gets up to `EMBER_DAEMON_DRAIN_SECS` (default
   30 s) to finish. The budget begins when the dispatcher observes the first
   shutdown request. Earlier work does not consume it, and later requests
   cannot restart it. Completed events are persisted as usual.
3. If the budget expires, the tick is abandoned: its claimed rows keep their
   `lease_until` and stay `claimed` — never marked `done`, never artificially
   retried. The log records `daemon.drain.timeout` and the process exits 0.
4. The engine stops the session, the lock is released.

On the next start the dispatcher's startup reclaim returns every expired
claim to `pending` **before** the first claim (`startup.reclaim` in the log),
so at-least-once delivery plus idempotent handlers means one effect
(`tests/t01_daemon.rs::sigkill_claim_is_reclaimed_and_effect_runs_once`).

### Engine supervision

The daemon gives engine startup 60 seconds to become ready. On a readiness
timeout it records `daemon.engine.overrun` with phase `readiness`, requests
shutdown and waits for the engine to exit before returning a startup error.

After dispatch drain and control-server shutdown, the engine gets 5 seconds
to reply. A reply timeout logs phase `reply`. Joining the thread then has
a separate 5-second warning budget. If cleanup is still running, the daemon
logs phase `cleanup` once and keeps waiting for the same thread. Thus an
unresponsive engine raises a warning within 10 seconds of the engine stop
request, subject to runtime scheduling. Neither timer is a forced exit.
The drain budget and time spent stopping other services are separate.

If the engine command channel closes during a turn, the session actor stops
reading commands, waits for that turn to finish and rejects queued prompts.
Closing the channel does not acknowledge shutdown or release the writer lock.

On an overrun, alert the service supervisor and inspect the stalled process.
Do not remove the instance lock or start another writer. Keep waiting for
a delayed commit where possible. If supervised process termination is
unavoidable, confirm the old process has exited before restart and reconcile
interrupted work before retrying external effects. A stop deadline imposed by
a service manager can interrupt cleanup. Allow for all shutdown phases.

## Logs

JSON lines in `<data-dir>/logs/daemon.log`, one object per line:
`{"ts":…,"level":"info","event":"dispatch.tick","claimed":3,…}`.

For `daemon.engine.stop`, `acknowledged` is 1 only when the engine replies
within five seconds. The `ack_status` field is `delivered` in that case.
A dropped reply (including shutdown during an active turn), a failed command
send or a timeout produces a warning with `acknowledged` set to 0 and
`ack_status` set to `reply_dropped`, `send_failed` or `timed_out` respectively.
The daemon still joins the engine thread. This field describes receipt of
the reply and does not establish that cleanup succeeded.

Rotation is bounded: when a line would exceed `EMBER_DAEMON_LOG_MAX_BYTES`
(default 4 MiB) the file becomes `daemon.log.1`, older files shift, and at
most `EMBER_DAEMON_LOG_BACKUPS` (default 3) rotated files are kept.

**Never logged:** event payloads, prompts, message bodies, credentials. Call
sites pass identifiers, counters and static outcome words only; values are
reduced to a single JSON-safe line so a crafted value cannot forge a record.

A shutdown reply and engine cleanup are separate outcomes. If cleanup fails,
look for the error event `daemon.engine.cleanup` with outcome `failed`,
`panicked` or `join_failed`. The daemon omits error and panic payloads from
the event. The acknowledgement bit and process exit policy are unchanged.
On restart the daemon marks interrupted agent attempts failed before admitting
new work. Check the affected runs before retrying any external action.

## Configuration

| Variable | Default | Meaning |
| --- | --- | --- |
| `EMBER_DATA_DIR` | `~/.ember` | data dir; lock, db, `logs/` live here |
| `EMBER_DB` | `<data-dir>/ember.db` | database override |
| `EMBER_DAEMON_SOCKET` | `<data-dir>/ember.sock` | control socket path override |
| `EMBER_DAEMON_DRAIN_SECS` | `30` | In-flight tick budget from the first shutdown request |
| `EMBER_WRITE_TIMEOUT_MS` | `10000` | Bound on publishing one control-socket frame (clamped 1 ms..=60 s). A timed-out or failed write shuts the connection down and releases its slot rather than leaving a truncated frame on the wire |
| `EMBER_DAEMON_LOG_MAX_BYTES` | `4194304` | rotation threshold |
| `EMBER_DAEMON_LOG_BACKUPS` | `3` | rotated files kept |
| `EMBER_DISPATCH_CONCURRENCY` | `4` | handlers in flight per tick |
| `EMBER_EVENT_LEASE_SECS` | `300` | claim lease (reclaim after a crash) |
| `EMBER_EVENT_MAX_ATTEMPTS` | `5` | failed attempts before a new event is marked `dead` |

Set `EMBER_EVENT_MAX_ATTEMPTS` to a positive integer. Missing or invalid values
use the default. An explicit per-event limit takes precedence, and an event
keeps the limit stored when it was first enqueued.

## Control socket and operational commands (T01 slice 5)

The daemon is the single writer of queue state, so operational commands do
not open the database: they talk to the daemon over a Unix domain socket.

* Path: `<data-dir>/ember.sock`, overridable with `EMBER_DAEMON_SOCKET`.
  The file is `chmod 0600` after bind; **ownership is the authentication**
  (no token/password in the payload), so a non-owner cannot connect. It is
  bound only after the instance flock is held, so any pre-existing socket
  file is stale and safe to replace; only the socket this process bound
  (matched by device + inode) is removed on exit.
* Framing uses JSON Lines, one JSON object per newline-terminated line.
  For example, `printf '{"v":3,"id":"a1","cmd":"status"}\n' | nc -U <data-dir>/ember.sock`.
  Protocol version 3 adds conversation history, turn failure, and cancellation
  events for the TUI. Upgrade the client and daemon together. Version 2
  clients receive a version mismatch before attaching.
  The caller's `id` is echoed in every response frame. Requests are limited
  to 64 KiB per line and response lines to 128 KiB, excluding the newline.
  Missing newlines are rejected. Malformed request lines and version
  mismatches receive typed errors. The connection closes after an oversized
  or unterminated request because it cannot safely resume reading.
* Large logical responses are split without changing the reply, stream or
  session snapshot payload. Each `"kind":"chunk"` line repeats `v` and `id`
  and carries an `offset`, `total` and `data` string. The positions count
  UTF-8 bytes in the encoded JSON response. Chunks are contiguous and carry
  up to 24 KiB of data before JSON escaping. The client delivers the decoded
  response only after all `total` bytes arrive under the same version and ID.
  A logical response exceeding 16 MiB receives `payload_too_large`. Partial
  responses and mismatched chunks fail as unreadable responses. Event windows
  and persisted session snapshot sources are budgeted in SQLite before their
  rows are copied into response objects, including worst-case JSON escaping.
  An oversized event or attach snapshot receives the same typed error.
* Commands: `status`, `runs.list` (up to 100 recent workflows), `run.pause {run_id, now}`, `run.resume {run_id}`,
  `global.pause`, `global.resume`, `events.tail {run_id?, follow}`,
  `shutdown`.
* CLI: `ember status`, `ember pause [<run>|--all] [--now]`,
  `ember resume [<run>|--all]`, `ember events [--run <id>] [--follow]`.
  First-token dispatch means
  `ember --once "status of this repo"` still treats the text as a prompt.
* Pause semantics (D5): workflow pause uses `runs.status`. New starts stay
  pending while settlements and control events can proceed. Global pause
  blocks claims. Legacy IDs retain `run_paused:<run_id>` and resume keeps
  `(available_at, id)` ordering. For legacy turns a soft pause
  lets the in-flight tool call finish, then interrupts; `pause --now`
  interrupts immediately and persists the interruption.
* `events --follow`: streams `stream` frames under one request `id` as new
  rows appear, then an `end` frame on daemon shutdown. Disconnecting the
  client ends that stream only; the daemon keeps serving. A non-`--follow`
  tail returns the newest 200 matching events in ascending ID order.
* Errors: no daemon listening (missing/refused socket) reports
  `no daemon is running (start one with 'ember daemon')`; a daemon speaking
  an unsupported protocol version reports the mismatch and asks for an
  upgrade of one side — the two are never conflated.

## Workflow runs

Start the daemon and publish a definition first. Each `ember run` command
makes one request to the owner socket. A successful start returns a
pending run pinned to the highest published version. Copy its `run_id`
into the following commands in place of `ID`.

```sh
ember run start example --mode step --input '{"tasks":["review"]}'
ember run status ID
ember run graph ID
ember run continue ID
ember run logs ID NODE
```

Use `ember run --help` for the full syntax. Input accepts inline JSON or
a UTF-8 JSON file. Rerun accepts a UTF-8 prompt file. The encoded request
must fit the 64 KiB socket limit. The graph uses ASCII. All other run
commands return JSON. Logs show attempt history, status, ports and timing.
They omit raw inputs, outputs, prompts and worker errors.

| CLI after `ember run` | Socket command | Fields |
|---|---|---|
| `start` | `run.start` | `def_id`, optional `input` (default `{}`) and `mode` (default `auto`) |
| `list` | `runs.list` | none |
| `status`, `graph`, `cancel` | `run.status`, `run.graph`, `run.cancel` | `run_id` |
| `logs` | `run.logs` | `run_id`, `node_key` |
| `continue` | `run.continue` | `run_id`, optional `node_key` and `branch_id` |
| `skip` | `run.skip` | `run_id`, `node_key`, `port`, optional `branch_id` |
| `rerun` | `run.rerun` | `run_id`, `node_key`, optional `branch_id`, `prompt_override` and positive `role_version` |
| `mode` | `run.mode` | `run_id`, `mode` (`auto` or `step`) |
| `pause`, `resume` | `workflow.pause`, `workflow.resume` | `run_id` of an existing workflow |

A successful control reply confirms the transaction. Node execution
continues asynchronously. Use `--branch-id` when a named node is held on
several branches. The workflow-only pause methods reject unknown IDs so
a mistyped ID cannot interrupt an unrelated legacy turn.

## TUI client mode (T01 slice 6)

On the interactive TTY path only, the TUI prefers driving a live daemon
session over the control socket; non-TTY output, `--once`, `--resume` and
the REPL never touch the socket and stay byte-identical (T7, `p4_parity`).

* The turn-driving logic extracted from the in-process TUI host into a
  `TuiDriver` seam: the same driver runs in-process (fallback) and behind
  the socket, so both paths render the same `UiEvent`s.
* The daemon owns exactly one session driver: a second TUI attach while a
  driver is live is rejected, approvals are bound-hash correlated and routed
  only to the requesting client, and detach is scoped to its own attach —
  a stale detach or prompt fails closed (`NotAttached` / `Unavailable`)
  and never evicts a newer attach. Reconnecting with the same client id
  resumes the same session.
* Attach policy: no daemon (or a stale socket) falls back to in-process
  mode with a notice; a live daemon speaking an incompatible protocol
  version fails closed instead of silently downgrading.
* Evidence: `tests/t01_tui_client.rs` (wire parity, reconnect, stale/mismatch
  probe, bound approval, second-driver rejection, stale-detach regression)
  and `scripts/p4-shots.sh --mode daemon|in-process` (the 24-shot suite
  through both paths; `ci.sh --full` runs both).

## HTTP ingress listener (T01 slice 7)

`ember daemon --http <host:port>` binds the daemon-hosted ingress listener
(D7, #26). It requires a `--features http-ingress` build plus
`EMBER_INGRESS_TOKEN`, and `--http` in a build without the feature fails
closed with a clear error — enabling the feature never opens a port by
itself.

* Authenticated `POST /v1/callbacks` / `POST /v1/telegram/webhook`
  deliveries enqueue `webhook.callback` / `webhook.telegram` events
  (dedup key = the legacy idempotency key, tenant in the payload; a key
  reused under another tenant conflicts instead of duplicating);
  `GET /v1/callbacks` lists them.
* At startup, before the listener serves its first request, any legacy
  `ingress.db` ledger is imported into the event queue with its original
  keys/timestamps (idempotent replay); cross-tenant conflicts refuse
  startup rather than serving a queue that disagrees with the ledger.
* The standalone `ember-ingress` binary remains for one compatibility
  release as a wrapper that delegates serve mode to `ember daemon --http`.
* Evidence: `tests/t01_ingress_daemon.rs` under `--features http-ingress`
  (callback enqueue, cross-tenant conflict, telegram enqueue, dispatcher
  claim, replay/restart idempotence, legacy import, wrapper delegation).
  With `http-ingress`, `tests/p3_service.rs` runs the same auth, replay,
  timeout, and body-limit checks against the legacy ledger and the daemon's
  event-backed recorder. `ci.sh --full` runs both suites in the ingress tier.

## Boundaries

The daemon registers workflow handlers alongside the acknowledge-only
`webhook.*` handler. Channel delivery belongs to T12.
Events of unregistered kinds follow the dispatcher's existing
contract (`failed` with `last_error = "no handler registered for kind …"`).

## Verification

```sh
cargo test --locked --test t01_daemon          # six subprocess acceptance tests
cargo test --locked --test t01_control         # control-socket round-trip acceptance tests
cargo test --locked --test t01_tui_client      # slice-6 TUI client acceptance tests
cargo test --locked --features http-ingress --test t01_ingress_daemon  # slice-7 ingress acceptance
cargo test --locked --lib daemon::             # lock/runtime/log/daemon units
EMBER_CI_MODE=native ./scripts/ci.sh --full
```

## Dispatcher recovery and ownership

A reclaim, pause lookup or claim failure aborts the polling loop. The daemon
records `dispatch.tick_error` and propagates its typed store error. Standalone
`Dispatcher::run` writes the same event name to stderr before returning.
Supervisors can use `run_checked` for a typed failure. Repair the database
or restore writer access before restarting.

A completed tick accounts for each claim (including skipped pause candidates)
in one bucket. The normal buckets are skipped, completed, retried, failed and
dead-lettered. The remaining cases are:

* `transition_errors` counts failed writes. A retained claim can be recovered
  after lease expiry. Inspect durable state before considering any replay.
* `retry_inspection_errors` counts successful retry writes whose resulting
  pending/dead state or attempt number could not be verified. The dispatcher
  inspects the row inside the retry transaction and reports only after commit. Do not assume another retry is due.
* `superseded` means the guarded update matched no claimed row. This includes
  intentional release on pause. A generation mismatch also lands here after reclaim.
* `deferred` leaves settlement to a worker or a later claim after capacity
  becomes available. A worker crash can leave a lease outstanding.

Handler errors and missing registrations are diagnostic counts that overlap
these buckets. The daemon reports aggregate counts in its rotating log.
Standalone polling emits one warning per continuous series of faulty ticks.
Deferred command workers report settlement write or read failures through
`dispatch.deferred_error`. Unmatched writes (stale receipts or publication
still outstanding) increment `dispatch.deferred_unsettled`. The daemon drains
these counters once per poll and when the claim loop ends. They contain no
event data and can be lost on abrupt shutdown. Recovery relies on leases.
A write or inspection fault imposes a minimum one-second poll interval in
both loops. Shutdown can interrupt that wait.

### Claim generations (#143, owner-approved draft)

The [owner-approved plan](https://github.com/Freeman-death/Ember/issues/143#issuecomment-7856352758)
uses migration 0020 to introduce a per-event generation table. The approved policy
is local to Ember. There is no upstream Infinity lease policy to inherit.
The generation advances in the transaction that grants each lease, including
pause-filtered claims and legacy command reservations. An expired receipt
remains valid until the queue actually releases or reclaims the event.
A release followed by a claim in the same second grants a different receipt.
Time changes may alter when recovery runs but cannot restore old authority.

The first generation starts at a randomized positive offset to reduce
accidental collisions across independent databases. Receipts are local to
one database and its trusted workers. They are not authorization tokens.
Never transfer them across databases, snapshots or backup restores.

Rust callers of completion, retry, failure and release must pass the opaque
`EventClaim` from the claimed row's `claim()` method instead of the event ID.
An ordinary read grants no authority. Event IDs and deduplication keys stay
stable across claims. No CLI or event payload migration is necessary.

* Acknowledge-only webhook and notification handlers use the dispatcher
  receipt, as do unknown handlers, failures and retries.
* Workflow admission of run starts, node events, cancellations and user
  commands checks the receipt in the write transaction. Direct pending
  workflow commands retain their transactional acknowledgement. Legacy
  commands reject settlement after handoff and never replay shell operands.
* Deferred commands check the receipt during capacity requeue, durable
  intent, publication and acknowledgement. Redelivery can acknowledge
  existing publication by its stable execution key. If a handoff wins
  during an external command, stale publication is refused. The original
  intent prevents a second spawn. Recovery may record a command failure
  without a result, even if the external effect occurred. Reconcile the
  external state before any manual action. SQLite cannot guarantee exactly
  one external effect.

Stop older writers and back up the database before upgrading. In-flight
0019 claims are recovered on lease reclaim. Rollback requires restoring the
pre-upgrade backup before using the old binary.

### Cancelling a running command

The daemon waits for its local command worker to exit before acknowledging
cancellation. While the attempt is live, its cancellation event returns to
the queue for one second without spending the retry budget. A cancelled
worker discards unpublished output. Cancellation cannot undo external
effects. After process death reconcile those effects against durable intent.
