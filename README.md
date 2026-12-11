# Ember

A local-first personal coding agent in Rust, built on the
[Hydro Infinity runtime](https://github.com/hydro-project/infinity).

Ember keeps Infinity's core invariant — execution slices never block on
external work; a waiting turn is pure persisted data — and adds the parts a
personal agent needs around it: a durable SQLite conversation/state store, a
job ledger for genuinely asynchronous work, tool approvals, and a CLI with a
Hermes-style `/model` picker.

> Status: P0 complete and shipped as v0.1.0. P1 (personal agent:
> budgeted loops, isolated subagents, scoped memory, skill import,
> hardened approvals) merged via PR #1; see [docs/P1.md](docs/P1.md).
> P2 (app/service workflows, bounded rework, staging pilot) merged
> via PR #2; see [docs/P2.md](docs/P2.md).
> P3 (Dokploy staging service: authenticated ingress, replay-safe
> callbacks, backup/restore) is implemented; see [docs/P3.md](docs/P3.md).
> P4 (ratatui TUI) is merged. The CLI, providers, tools, and
> restart/resume machinery are implemented; see "Verified
> behaviour" below for what has actually been exercised end to
> end, and "Known limitations" for what has not.
>
> Current work happens on branch **`development`**. **T00/T00b
> quality hardening is complete** on `development` (landing on
> `main` via PR #16) — scorecard in
> [docs/QUALITY.md](docs/QUALITY.md), architecture in
> [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), threat model in
> [SECURITY.md](SECURITY.md). The T-card roadmap index is
> [docs/tasks/00-INDEX.md](docs/tasks/00-INDEX.md); the P5–P7
> security mode is **FROZEN** behind the `security` cargo
> feature (default off).

## Install / update

One line — requires an authenticated `gh` CLI (the repo and its releases
are private):

```sh
gh api repos/Freeman-death/Ember/contents/scripts/install.sh -H "Accept: application/vnd.github.raw+json" | bash
```

This downloads the latest GitHub release for your platform (macOS arm64
or Linux x86_64), verifies its SHA-256 checksum, smoke-tests the binary,
and installs it to `~/.local/bin/ember`. Re-run the same command to
update. Pin a version by appending the env to the pipe — `... |
EMBER_VERSION=v0.1.0 bash` — or install elsewhere with
`EMBER_INSTALL_DIR=/some/dir`. Then smoke-test with `ember --doctor`.

No `gh` handy? Build from source instead (see Quick start below), or
run `./scripts/install.sh` from a checkout.

## Quick start

```sh
cargo build
# Offline deterministic model (no API key needed):
./target/debug/ember --fake --permission-mode allow --once "hello"
# Live OpenRouter (key from OPENROUTER_API_KEY or ~/.hermes/profiles/software-builder/.env):
./target/debug/ember --once "read file Cargo.toml and tell me the package name"
# Interactive TUI (TTY; falls back to the legacy REPL off-TTY):
./target/debug/ember
./target/debug/ember --doctor     # environment + provider checks (secrets redacted)
./target/debug/ember --models     # live tool-capable model catalog
```

In the TUI: just type to chat. Slash commands: `/model` (fuzzy picker
overlay), `/context`, `/usage`, `/sessions`, `/memory`, `/status`,
`/tools`, `/skills`, `/skill
<name>`, `/stop <id>`, `/purge <id>`, `/new`, `/help`, `/exit`.

## How it works

```
REPL / --once
   └─ Infinity local system (infinity-agent-core 0.2)
        ├─ ModelSource (resolved per round) ── DynamicModelSource
        │     ├─ OpenRouterProvider   (primary; implements ModelProvider over
        │     │                        chat/completions SSE + tool calls + usage)
        │     └─ ScriptedProvider     (--fake; deterministic offline model)
        ├─ ConversationStore / StateStore ── SQLite (WAL)
        ├─ Tools
        │     ├─ read / list / search          (sync, auto-allowed)
        │     ├─ write / edit / shell          (sync, approval-gated)
        │     └─ run_delayed_job               (async, approval-gated)
        └─ Job ledger (SQLite, Ember-owned)
              └─ detached worker process: ember __job-worker …
```

Design points that matter:

- **Infinity is a dependency, not a fork.** Ember pins the published `0.2`
  crates and implements three seams: `ModelProvider`, `ConversationStore`,
  and `StateStore`. `/model` switching works because Infinity resolves the
  model per completion round (`ModelSource`); Ember persists the selection
  and the next round picks it up.
- **Async work outlives the agent.** `run_delayed_job` persists dispatch
  intent to the job ledger *before* spawning a separate detached worker
  process. The worker sleeps outside the agent, writes its result to the
  ledger, and exits. Killing Ember mid-job does not kill or rerun it:
  on restart Ember reconciles the ledger, delivers the result with a stable
  dedup id, and continues the turn. Delivery is marked only after the send;
  a crash in between redelivers with the same dedup id and the runtime
  deduplicates against history.
- **Tools are typed and gated.** Read-only tools run automatically.
  Write/edit/shell/background-job require approval, bound to the exact
  tool + arguments, prompted on `/dev/tty`, fail-closed without a terminal,
  and audit-logged to `<data-dir>/approvals.log`. All paths are confined to
  the workspace root (symlink-aware), and shell children inherit only an
  allowlisted environment (`PATH, HOME, USER, LOGNAME, SHELL, LANG, LC_*,
  TERM, TMPDIR, TZ, PWD`, plus anything named in `EMBER_SHELL_ENV_ALLOW`).
- **Credentials never enter the repo.** The OpenRouter key is resolved from
  `OPENROUTER_API_KEY`, `EMBER_ENV_FILE`, the existing Hermes profile `.env`
  (`~/.hermes/profiles/software-builder/.env`), `~/.hermes/.env`,
  `~/.config/ember/.env`, or `./.env` — in that order — and is never logged.

Data lives in `<data-dir>` (`EMBER_DATA_DIR`, else `$XDG_DATA_HOME/ember`,
else `~/.ember`): `ember.db` (conversations, state, jobs), `settings.json`
(provider/model/thread selection), `approvals.log`, `jobs/*.log`.

## P0 proof (restart and resume)

The acceptance test for the first milestone: start a delayed job, kill the
agent while it waits, restart, and observe the result delivered and the turn
continued **without rerunning the job**:

```sh
cargo test --test p0_restart   # kill during job → --resume → executions == 1, delivered once
```

`tests/p0_restart.rs` drives the real binary as a subprocess with the
scripted model, SIGKILLs it mid-job, restarts with `--resume`, and asserts
on the SQLite ledger (one job row, `executions = 1`, `delivered_at` set,
second `--resume` is a no-op).

## Verified behaviour

Recorded as implemented and exercised during the P0 build (re-run
`cargo test` to reproduce):

- Unit tests: SQLite store/ledger round-trip incl. execution-count-once
  semantics; OpenRouter catalog filtering and request conversion (system,
  assistant tool calls, tool results); scripted provider routing; local
  tools read/write/edit/search with workspace-escape rejection.
- Fake-model CLI: `--once` plain turn; `--fake … "read file …"` tool turn;
  thread id persisted in settings and reattached across processes.
- P0 restart proof (`cargo test --test p0_restart`): real binary SIGKILLed
  mid-job; `--resume` delivers the detached worker's result, continues the
  turn, and the ledger shows exactly one execution (`executions = 1`);
  a second `--resume` is a no-op. Repeated runs pass consistently.
- Live OpenRouter (zero-priced `stealth/tinsel-alpha` at probe time):
  `--doctor` catalog (374 tool-capable models), a plain `--once` turn, and a
  tool-using turn (`read Cargo.toml` → correct answer, exits promptly,
  usage recorded). Flags work in any order around `--once "<prompt>"`.
- P1 guardrails + isolated subagents (branch `p1-guardrails-subagents`):
  root and per-worker budget caps (rounds/tokens/tool-calls/wall-clock,
  env-tuned, persisted in `thread_scopes`); workers are read-only threads
  spawned via upstream `spawn_thread` with fresh context, scoped toolsets
  (config source + runtime gate before the approver), and depth/concurrency
  caps enforced at the store seam; `stop_child` (parent tool + `/stop` CLI)
  and a budget supervisor stop workers with a synthesized parent report;
  late child reports are drained after each root turn. On restart, open
  children left by the previous process are reconciled the same way
  (stopped, parent notified exactly once) and reports lost in the crash
  are redelivered — a clean report is never duplicated. Shell timeouts
  now kill the whole process group. Approvals are per-call bound with a
  fail-closed mode and an integrity-tested audit log (each bound line
  carries `thread=`/`call=` ids and a hash over tool + args + thread +
  call, binding the decision to that exact call). In ask mode, args too
  long to display in full (>500 squashed chars) are denied outright
  without prompting, so truncated-display args never execute unseen;
  allow mode is the documented carve-out (owner policy, no display).
  Covered offline by `tests/p1_subagents.rs`
  and `tests/p1_approvals.rs`.
- P1 scoped memory (slice 5): a durable `memory` table scoped to the
  thread tree; recall is injected into the resolving thread's prompt and
  follows the same ancestry/fresh boundary as history (a `fresh_context`
  child recalls no parent memory; an inherit child recalls up to its spawn
  point). `remember {key, value}` (root threads only) writes a fact;
  deletion is a tombstone (`/purge <id>` or the store API) that purges the
  thread's messages/memory rows while keeping its `threads` row so the
  parent's spawn-call resolution still works. Covered by `tests/p1_memory.rs`.
- P1 on-demand skill import (slice 6): discovery scans
  `<workspace>/.ember/skills` and the user skills dir (default
  `~/.hermes/skills`, override `EMBER_USER_SKILLS_DIR`) reading frontmatter
  `name`/`description` only — bodies are never copied or stored (only a
  body hash). Activation is explicit only (`load_skill` tool or `/skill
  <name>`) and per-thread; the root prompt lists the catalogue without
  bodies, an activated skill's body is injected from the next resolve, and
  sibling/worker threads stay unactivated (no auto-activation). Covered by
  `tests/p1_skills.rs`.
- P2 app/service workflows (branch `p2-app-service-workflows`): versioned
  stage templates (`app`: design→build→test→review→approve→staging_deploy;
  `service`: brief→build→test→review→approve→private_preview) persisted
  per run with template version; artifact snapshots bind a SHA-256 manifest
  revision to an immutable snapshot copy; test evidence captures the exact
  command, exit code, and log hash; review evidence must come from a
  distinct reviewer; approvals bind one exact revision+action (a revision
  change invalidates prior approval); failed/missing gates block
  approve/promote/preview; rework is capped (`EMBER_WORKFLOW_MAX_REWORK_ATTEMPTS`,
  default 3) then escalates to the operator; staging promotion copies the
  approved snapshot only and verifies by hash read-back (staging is a local
  directory in P2 — no production path exists in the API). Service briefs
  use the same pattern with a private preview; `send`/`publish`/`dns` each
  need their own approval and are recorded with no external effect.
  Driven via `ember workflow <cmd>` (`scripts/pilot-p2.sh` runs the
  disposable-app pilot) and root-only model tools
  (`workflow_create/status/approve/promote/preview`, approver-bound).
  Covered by `tests/p2_workflows.rs` (10 tests incl. binary-level pilot).
- P4 TUI (default interactive interface on a TTY): Devin-frame shell with
  `/help`, `/model` fuzzy picker, `/context`, `/usage`, `/sessions`,
  `/memory` overlays, TUI approval dialog (`esc` denies, fail-closed),
  and clock-based TTFT/TPS metrics (provider-reported tokens only;
  `≈` labels on estimates). Under `--fake` the scripted provider is
  instantaneous, so self-check TPS values are unrepresentative of live
  models. The transitional `--classic` flag was removed in P4 M4 —
  there is no flag-selected REPL; non-TTY stdin/stdout still uses the
  legacy REPL/`PlainSink` paths byte-for-byte (T7 parity).
- `/model` overlay inside the TUI is the interactive picker; the
  numbered-list fallback remains only for non-TTY/pipe use.

## Known limitations (v1)

- `/new` clears the saved thread and takes effect on restart;
  mid-process thread swap is not yet wired (`/sessions` states
  restart-required honestly rather than faking an in-process switch).
- The TUI needs a TTY on stdin+stdout; piped/non-TTY runs use the
  legacy REPL and `--once` paths (byte-identical, T7 parity). The
  numbered-list model fallback likewise only applies off-TTY.
- Reasoning blocks are not replayed to OpenRouter; image tool results are
  placeholders.
- One provider (OpenRouter) plus the offline scripted provider. The
  registry/`ModelProvider` seam is where additional providers slot in.
- P2 staging is a local directory stand-in for the pilot gate (the
  approved-revision-only + hash read-back contract is the deliverable);
  real staging/VPS targets are P3. External send/publish/dns actions are
  authorization records only — P2 performs no such effect.

## Configuration

| Env var | Meaning |
|---|---|
| `OPENROUTER_API_KEY` | OpenRouter key (preferred source) |
| `EMBER_MODEL` | Default model id |
| `EMBER_DATA_DIR` / `EMBER_DB` | State directory / database path |
| `EMBER_WORKSPACE` | Workspace root (default: cwd) |
| `EMBER_PERMISSION_MODE` | `ask` (default) \| `allow` \| `deny` |
| `EMBER_FAKE_MODEL=1` | Use the scripted offline model |
| `EMBER_ENV_FILE` | Extra `.env` file to read the key from |
| `EMBER_SHELL_ENV_ALLOW` | Comma-separated extra env names (or `PREFIX_*` patterns) inherited by shell/job/workflow child processes; everything not allowlisted is dropped |
| `EMBER_TURN_TIMEOUT_SECS` | Per-turn deadline (default 900) |
| `EMBER_MAX_ROUNDS_PER_TURN` / `EMBER_MAX_TOKENS_PER_TURN` | Root-turn budget caps (0 = unlimited) |
| `EMBER_MAX_SUBAGENT_DEPTH` / `EMBER_MAX_CONCURRENT_SUBAGENTS` | Subagent spawn caps enforced at the store seam (defaults 1 / 4) |
| `EMBER_USER_SKILLS_DIR` | User skills dir for slice-6 discovery (default `~/.hermes/skills`, read-only) |
| `EMBER_CHILD_MAX_ROUNDS` / `EMBER_CHILD_MAX_TOKENS` / `EMBER_CHILD_MAX_TOOL_CALLS` / `EMBER_CHILD_TIMEOUT_SECS` | Per-worker budgets (defaults 20 / 200000 / 40 / 600; supervisor stops over-budget workers) |
| `EMBER_WORKFLOW_MAX_REWORK_ATTEMPTS` | P2 bounded-rework cap (default 3; exceeding it escalates the run to the operator) |
| `EMBER_WORKFLOW_TEST_TIMEOUT_SECS` | Wall-clock limit for one P2 workflow test command (default 1800; on timeout the whole process group is killed and failed evidence with exit `-1` is recorded) |
| `EMBER_INGRESS_TOKEN` / `EMBER_INGRESS_TENANT` / `EMBER_INGRESS_DB` / `EMBER_INGRESS_ADDR` | P3 `ember-ingress` service: bearer token (required, ≥16 chars), tenant (default `staging`), ledger DB path, listen address — see [docs/P3.md](docs/P3.md) |

CLI flags `--workspace`, `--provider`, `--model`, `--permission-mode`,
`--fake`, `--once`, `--resume`, `--doctor`, `--models` override the above.

### Child-process environment (allowlist)

**Behaviour change (T00):** shell commands, background-job workers,
workflow test commands and the self-update smoke probe no longer inherit
the caller's environment minus dangerous names. They inherit **only** an
allowlist:

* `PATH, HOME, USER, LOGNAME, SHELL, LANG, TERM, TMPDIR, TZ, PWD`
* every name starting with `LC_`
* every name listed in `EMBER_SHELL_ENV_ALLOW`

`EMBER_SHELL_ENV_ALLOW` is comma-separated; an entry ending in `*` is a
prefix pattern (`CARGO_*` allows `CARGO_HOME` and `CARGO_TARGET_DIR`).
Everything else is dropped — including build-tool variables a project may
depend on: `CARGO_HOME`, `RUSTUP_HOME`, `NODE_ENV`, `NPM_CONFIG_*`,
`GOPATH`, `JAVA_HOME`, `VIRTUAL_ENV`, `PYTHONPATH`. A name is never
inherited just because it looks harmless: the allowlist is the whole
contract, and unknown secrets (`MY_WEIRD_KEY`, future provider keys) cannot
leak by accident.

Worked examples:

```sh
# Rust project: let cargo/rustup find their home directories
export CARGO_HOME="$HOME/.cargo"
export RUSTUP_HOME="$HOME/.rustup"
export EMBER_SHELL_ENV_ALLOW="CARGO_HOME,RUSTUP_HOME"

# Node project: pass NODE_ENV and any NPM_CONFIG_* setting
export NODE_ENV=test
export EMBER_SHELL_ENV_ALLOW="NODE_ENV,NPM_CONFIG_*"
```

A command that needs a variable not listed here sees it as unset (the
allowlist is applied with `env_clear` first). Extend the list rather than
exporting the whole environment. The default list and matching rules live
in `src/sys/env.rs`.

## Usage accounting

Each completed model call persists one `message_usage` row (tokens by kind,
model, provider-reported cost when present) keyed to the assistant message
it produced. Token fields are exactly what the provider reports in its
`usage` object — unreported fields stay NULL, historical messages recorded
before this feature have no rows and are never backfilled or estimated.
Aggregates (per-thread / global / per-model / per-day) live in `src/store/usage.rs`;
`scripts/hostwatch_push.py` surfaces them to Hostwatch. See
[docs/USAGE.md](docs/USAGE.md).

## Development pipeline

No GitHub Actions — the pipeline runs locally with Docker:
DESIGN (bump the version in `Cargo.toml`, tag `vVERSION`, push) →
LOCAL BUILD/TEST (`./scripts/ci.sh` runs `docker build --target test`
on `rust:1-slim`: fmt, clippy, and the full test suite including the P0
restart test) → SHIP LOCALLY (`./scripts/release.sh vVERSION`: Docker
cross-builds Linux x86_64, host cargo builds macOS arm64 — Docker cannot
emit macOS binaries — tarballs + SHA-256 checksums land in `dist/`, and
`gh release` publishes them from this machine). See
[docs/PIPELINE.md](docs/PIPELINE.md) for prerequisites, `--dry-run`,
failure semantics, installing from a tarball, and limitations.
P4 TUI screenshot evidence: `./scripts/p4-shots.sh` drives the real
`--fake` binary under tmux and writes 24 PNGs (S1–S8 ×
80×24/120×40/200×50) plus a manifest to `shots/p4/`; it exits
non-zero on any missing/blank shot (T11), and `--verify` re-checks
an existing capture set.

License: Apache-2.0 (matching upstream Infinity).
