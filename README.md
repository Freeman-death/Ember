# Ember

A local-first personal coding agent in Rust, built on the
[Hydro Infinity runtime](https://github.com/hydro-project/infinity).

Ember keeps Infinity's core invariant — execution slices never block on
external work; a waiting turn is pure persisted data — and adds the parts a
personal agent needs around it: a durable SQLite conversation/state store, a
job ledger for genuinely asynchronous work, tool approvals, and a CLI with a
Hermes-style `/model` picker.

> Status: P0 complete (v0.1.0 released); pipeline fixes landing. The CLI,
> providers, tools, and restart/resume machinery are implemented; see
> "Verified behaviour" below for what has actually been exercised end
> to end, and "Known limitations" for what has not.

## Quick start

```sh
cargo build
# Offline deterministic model (no API key needed):
./target/debug/ember --fake --permission-mode allow --once "hello"
# Live OpenRouter (key from OPENROUTER_API_KEY or ~/.hermes/profiles/software-builder/.env):
./target/debug/ember --once "read file Cargo.toml and tell me the package name"
# Interactive REPL:
./target/debug/ember
./target/debug/ember --doctor     # environment + provider checks (secrets redacted)
./target/debug/ember --models     # live tool-capable model catalog
```

In the REPL: just type to chat. Slash commands: `/model` (provider picker,
then model picker — arrow keys), `/status`, `/tools`, `/new`, `/help`, `/exit`.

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
  the workspace root (symlink-aware), and shell children do not inherit
  secret-looking environment variables.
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
- `/model` picker non-TTY fallback: provider → model selection persists to
  `settings.json` and applies from the next round. The interactive
  arrow-key (raw-mode) path shares the same selection code but has not been
  exercised in a real terminal yet.

## Known limitations (v1)

- Shell timeout reports failure but the child process may keep running
  (process-group kill is a hardening item).
- `/new` clears the saved thread and takes effect on restart;
  mid-process thread swap is not yet wired.
- The picker falls back to a numbered list when stdin/stderr are not TTYs.
- Reasoning blocks are not replayed to OpenRouter; image tool results are
  placeholders.
- One provider (OpenRouter) plus the offline scripted provider. The
  registry/`ModelProvider` seam is where additional providers slot in.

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
| `EMBER_TURN_TIMEOUT_SECS` | Per-turn deadline (default 900) |

CLI flags `--workspace`, `--provider`, `--model`, `--permission-mode`,
`--fake`, `--once`, `--resume`, `--doctor`, `--models` override the above.

## Development pipeline

No GitHub Actions — the pipeline runs locally with Docker:
DESIGN (bump the version in `Cargo.toml`, commit, push the branch) →
LOCAL BUILD/TEST (`./scripts/ci.sh` runs `docker build --target test`
on `rust:1-slim`: fmt, clippy, and the full test suite including the P0
restart test) → tag `vVERSION` and push it only after that gate is
green → SHIP LOCALLY (`./scripts/release.sh vVERSION`: Docker
cross-builds Linux x86_64, host cargo builds macOS arm64 — Docker cannot
emit macOS binaries — tarballs containing `ember`, `README.md`, and
`LICENSE` at the archive root, plus SHA-256 checksums, land in `dist/`,
and `gh release` publishes them from this machine; `--dry-run` builds,
packages, and checksum-verifies locally and skips publishing). See
[docs/PIPELINE.md](docs/PIPELINE.md) for prerequisites, `--dry-run`,
failure semantics, installing from a tarball, and limitations (including
the Linux binary's glibc 2.36 floor).

License: Apache-2.0 (matching upstream Infinity).
