# Ember

Ember is a local-first coding agent in Rust built on the
[Hydro Infinity runtime](https://github.com/hydro-project/infinity).
Ask questions, inspect code and approve edits or shell commands from your
terminal. Ember stores conversations, jobs and workflows locally in SQLite.

## Install and try Ember

[v0.3.1 is published on GitHub](https://github.com/Freeman-death/Ember/releases/tag/v0.3.1).
On **macOS arm64** or **Linux x86_64**, install the latest stable release:

```sh
curl -fsSL https://raw.githubusercontent.com/Freeman-death/Ember/main/scripts/install.sh | bash
export PATH="$HOME/.local/bin:$PATH"
ember --help
```

The installer verifies SHA-256 and smoke-tests the binary before installing
it to `~/.local/bin/ember`. Add the `export` line to your shell profile if
needed. Rerun the installer to update, or replace `| bash` with
`| EMBER_VERSION=v0.3.1 bash` to pin that release.

### Try it offline

The scripted provider needs no API key. Run this from your workspace:

```sh
ember --fake --provider scripted --once "hello"
```

Expected reply: `Scripted reply to: hello`. For an interactive offline
session, run `ember --fake --provider scripted` in a terminal without a
running Ember daemon. An attached TUI uses the daemon's provider settings.

### Use OpenRouter

Set `OPENROUTER_API_KEY` in your environment or put `OPENROUTER_API_KEY=…`
in a private `~/.config/ember/.env` file. Never commit the key. Live prompts
go to OpenRouter and may incur charges.

```sh
ember --provider openrouter --doctor
ember --provider openrouter --once "Summarize this project from its README"
ember --provider openrouter                 # interactive TUI
```

If you use a daemon, configure the key and provider there before starting it.

### Build from source

With Git and Rust installed, try the `development` branch instead of the release:

```sh
git clone --branch development https://github.com/Freeman-death/Ember.git
cd Ember
cargo build --locked --bin ember
./target/debug/ember --fake --provider scripted --once "hello"
```

## Daemon and workflows

The published release includes the daemon and workflow runner.

Start `ember daemon --foreground` in one terminal. In another, use
`ember status` and `ember events --follow` with the same data directory.
The interactive TUI attaches to the daemon or runs locally without a socket.
Use `ember pause --all` to block new claims and
`ember resume --all` to resume. For a legacy turn, `ember pause ID`
lets the current tool finish. Use `ember pause ID --now` to interrupt it
immediately.

Inspect workflows with `ember workflow defs list`, `ember run list` and
`ember run graph ID`. Step mode pauses for inspection. Reruns preserve
earlier attempts. Workflow agents pin their role version and permissions.
Gates recheck the reviewed revision before local promotion.

Published settings such as `{"env_allow":["CARGO_HOME","BUILD_*"]}`
extend the operator allowlist for trusted command nodes. Workflow commands
strip credential-like names even when explicitly granted. Keep secrets
out of build variables. Tainted contexts require fresh human approval
for sensitive calls and cannot authorize them unattended.

See [daemon controls](docs/DAEMON.md), [workflow agents](docs/WORKFLOW-AGENTS.md)
and [acceptance evidence](docs/releases/v0.3.0-evidence.md).

## Web client preview (development only)

Open `web/preview/index.html` from a local checkout to explore the workflow
editor, settings and approval queue. This [offline prototype](web/preview/README.md)
simulates both local and SSH connections. It does not control a daemon.

## Terminal usage and recovery

In terminals that support bracketed paste, pasting inserts text at the TUI
cursor. The prompt scrolls to keep the cursor visible across line breaks and
wrapped words. Sent messages retain their muted color across rows.
Press Enter to send the draft once. Multiline drafts are sent as
chat text even when they start with `/`. Ember preserves indentation and
line breaks, normalizes CRLF and CR to LF, and strips other control
characters except tabs. Paste is ignored during turns, overlays and approvals.

Slash commands include `/model` (fuzzy picker
overlay), `/context`, `/usage`, `/sessions`, `/memory`, `/status`,
`/tools`, `/skills`, `/skill
<name>`, `/stop <id>`, `/purge <id>`, `/new`, `/help`, `/exit`.

Use Up and Down for prompt history, including from an empty draft. Page Up
and Page Down scroll the transcript. Slash suggestions rank exact names,
prefixes, fuzzy names and then descriptions. Tab completes a command and
Enter runs the selected match. In an approval, arrows and page keys scroll
the request. Esc denies it even after a resize. Enlarge the terminal if
the controls cannot fit.

Use `/sessions` to switch conversations while idle and `/new` to start a clean
thread. Ember restores recent conversation text when reopening a thread.
`ember --resume` delivers pending job results for the saved thread and exits.
`--once` resumes first. If resume fails, both commands exit 1; `--once` does
not submit the new prompt. After a database-busy error, let the writer finish,
run `ember --resume`, then submit the prompt once.

If a pending job has no recorded worker PID or the worker appears gone,
Ember checks the ledger again after 250 ms. If the same job still lacks a
live worker and a result, resume reports an uncertain outcome. It leaves
that job unchanged and never reruns it. Inspect the job ledger, worker log
and any external effects before retrying. A PID is a waiting hint, not
proof of worker identity or success. A PID that still appears live keeps
the existing wait budget (3,701 polls of 250 ms, about 15 minutes plus I/O).

SQLite waits up to 5 seconds **per operation**. The contention tests allow
20 seconds for an initialized offline CLI with a single orphaned job or a
completed job awaiting delivery, including startup. This is not a global
deadline for live workers, provider calls or multiple jobs.

CLI parsing errors exit 2 and write short diagnostics to stderr. Use
`ember --help` for the full usage. Choose an existing workspace directory and
a permission mode of `ask`, `allow`, or `deny`. An unavailable terminal,
a policy denial and an interactive refusal have distinct explanations.
A completed chat turn can still exit successfully after a tool fails.
The offline scripted provider preserves filename case and limits tool-result
continuations to the triggering turn.

### Agent prompt profiles

In the TUI, enter `/profile`, move with ↑ or ↓ and press Enter to switch.
Esc cancels. The current conversation stays open. The next turn uses the
chosen prompt and the selection persists across restarts. The picker also
works with a running daemon that supports this command. Finish the current
turn and any worker activity before switching.

The picker supports up to 1,024 IDs of 4 KiB each, totaling at most 1 MiB.

Run `ember profile list` to see prompt profile IDs. The asterisk marks the
profile selected for the next agent session. Run `ember profile use <id>` to
select an existing profile in the same database Ember uses for conversations
(`EMBER_DB` or the database in `EMBER_DATA_DIR`). Use `ember profile use default`
to select the default profile again.

A CLI selection applies when you next start Ember in-process or restart
its daemon. An already running agent keeps its loaded profile across thread
switches and uses it for new workers in that session. Profile selection
changes the root prompt and worker preamble. Tool permissions and
workflow role definitions follow their existing rules.

Write your root prompt in `root.txt`, then create and select a profile.
Use `edit` to update individual fields, such as the worker instructions in
`worker.txt`.

```sh
ember profile create focused --prompt-file root.txt --name "Focused work"
ember profile use focused
ember profile edit focused --worker-preamble-file worker.txt
ember profile edit focused --prompt-file revised-root.txt
```

Creation requires a unique ID and `--prompt-file`. The name defaults to the ID.
Omit `--worker-preamble-file` to copy the current default profile's worker
preamble. Both commands accept the same three flags. An edit requires at
least one field and preserves all omitted fields. Neither command switches
profiles. Supply nonblank UTF-8 text files up to 64 KiB each. Newlines are
preserved. When you edit a profile in use, newly loaded workers can pick up
the new text while running threads still use cached prompts. Restart Ember
or its daemon to apply the edits consistently.

## How it works

<p align="center">
  <img src="docs/diagrams/architecture-current.svg" width="680"
       alt="Ember architecture today: terminal/TUI, workflow CLI and ember-ingress feed one agent loop; the loop calls file/shell tools, read-only subagents, memory/skills and background jobs; a safety gate, a hardcoded workflow engine and the frozen security mode sit around it; everything persists to SQLite.">
</p>

The agent loop checks tool calls against approval rules and budgets.
Ember records background job intent in SQLite before dispatch so it can
reconcile jobs after a restart. If the outcome is uncertain, inspect the
ledger and external effects before retrying.

### One agent turn

<p align="center">
  <img src="docs/diagrams/agent-turn-loop.svg" width="680"
       alt="One Ember turn: the message is saved, a model round runs; if the model calls a tool it passes the safety gate, runs, its result is saved and the next round starts; if not, the turn ends and the reply is shown.">
</p>

A turn ends when the model stops calling tools or a budget (rounds,
tokens, tool calls, wall clock) runs out. A waiting turn is persisted data,
not a thread blocked on external work. See [terminal usage and recovery](#terminal-usage-and-recovery)
for how `--resume` handles pending results.

### Module map

```
TUI / REPL / --once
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
  ledger, and exits. A detached worker can outlive Ember. On resume,
  Ember reconciles the ledger without rerunning the job and delivers
  available results with a stable dedup id. Delivery is marked only after the send;
  a crash in between redelivers with the same dedup id and the runtime
  deduplicates against history.
- **Tools are typed and gated.** Read-only tools run automatically.
  Write/edit/shell/background-job require approval, bound to the exact
  tool + arguments, prompted on `/dev/tty`, fail-closed without a terminal,
  and audit-logged to `<data-dir>/approvals.log`. CLI, TUI and daemon approvals
  require a successful append and data sync before execution. If recording
  fails, the tool is denied and a warning omitting the arguments and file
  path is written to stderr. The log must be a readable, appendable regular
  file. Lock contention has a 250 ms budget. An incomplete last line blocks
  further grants until the operator preserves and repairs the log. A log entry records a decision, not completion
  of the action. Plain CLI transcripts show `[redacted]` for tool arguments
  unless the registry classifies the tool as a local read. This applies
  even when the call is denied. Approval prompts, audit records and tool
  results retain their original format. Workflow agents use a separate
  SQLite approval broker. A live worker can act only after the transaction
  marks exactly one matching decision consumed and commits. A skipped update
  denies the call. All paths are confined to
  the workspace root (symlink-aware), and shell children inherit only an
  allowlisted environment (`PATH, HOME, USER, LOGNAME, SHELL, LANG, LC_*,
  TERM, TMPDIR, TZ, PWD`, plus anything named in `EMBER_SHELL_ENV_ALLOW`).
- OpenRouter streams require complete UTF-8 lines of at most 1 MiB before LF.
  Invalid encoding, oversize lines or a partial last line abort tool assembly.
- OpenRouter tool arguments are assembled across deltas before dispatch. An
  absent or empty argument string denotes `{}`. Malformed nonempty JSON
  rejects the whole call batch without displaying argument contents.
- **Credentials never enter the repo.** The OpenRouter key is resolved from
  `OPENROUTER_API_KEY`, `EMBER_ENV_FILE`, `~/.config/ember/.env`, or `./.env`
  — in that order — and is never logged. Ember never reads `~/.hermes` at
  runtime; `ember import hermes [--skills] [--env]` is the explicit,
  one-time copy-in path, and `ember --doctor` warns (without printing any
  key) when a key/skills exist only under `~/.hermes`.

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

## Milestone evidence

These are historical results, not a current model catalog or pricing guide.
See [architecture](docs/ARCHITECTURE.md), [quality](docs/QUALITY.md) and
the [threat model](SECURITY.md). P5–P7 security mode remains **frozen**
behind the default-off `security` Cargo feature.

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
  `~/.config/ember/skills`, override `EMBER_USER_SKILLS_DIR`) reading frontmatter
  `name`/`description` only — discovery never copies or stores bodies (only a
  body hash); the explicit `ember import hermes --skills` command is the one
  path that copies `SKILL.md` files into the Ember skills dir. Activation is explicit only (`load_skill` tool or `/skill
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
- On small terminals the TUI uses a one-line `EMBER` wordmark when the
  full logo does not fit. Press `?` at an empty prompt for help. In help,
  context, usage, tools and skills, arrows and PgUp/PgDn scroll up to
  the last page. Tool and skill descriptions wrap to fit the terminal.
  At 80×24, help pairs command descriptions with a shortcut guide.
  The slash menu marks selection with a foreground pointer (`›`, or `>`
  in a C locale), without a highlighted strip. Esc dismisses the menu.
- Approval requests and decision keys use mint; errors use red. Input and
  progress stay neutral. `NO_COLOR` removes styling; `REQUEST:` and `ERROR:`
  remain readable. The TUI uses darker accents when `COLORFGBG` indicates
  a white background (7 or 15), without querying the terminal. Approval
  still requires an explicit `y` for the specific call; `n` or Esc denies.
- `/model` overlay inside the TUI is the interactive picker; the
  numbered-list fallback remains only for non-TTY/pipe use.

- T00 quality hardening (no behaviour changes except the documented
  environment allowlist): property tests over path confinement, revision
  hashing and approval binding, which found and fixed a symlink-escape bug
  in workspace confinement; file-tool and shell `cwd` I/O through a
  `cap-std` directory handle; `unsafe` confined to `src/sys/` with SAFETY
  notes; ingress on `axum` with header timeouts and a connection cap;
  numbered schema migrations with checksums; fuzzing of skill frontmatter
  and workflow manifests; `ingress` and `tools/local` line coverage above
  95%. Measurements in [docs/QUALITY.md](docs/QUALITY.md).

## Known limitations

- The TUI needs a TTY on stdin+stdout; piped/non-TTY runs use the
  legacy REPL and `--once` paths (byte-identical, T7 parity). The
  numbered-list model fallback likewise only applies off-TTY.
- Reasoning blocks are not replayed to OpenRouter; image tool results are
  placeholders.
- One provider (OpenRouter) plus the offline scripted provider. The
  registry/`ModelProvider` seam is where additional providers slot in.
- P2 staging promotes approved snapshots to a local directory with hash
  verification. Send, publish and DNS approvals record authorization only.
- The native workflow runner uses published definitions. Per-agent Git
  worktrees remain deferred.
- `ember-ingress` records Telegram updates; it does not send replies.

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
| `EMBER_USER_SKILLS_DIR` | User skills dir for slice-6 discovery (default `~/.config/ember/skills`) |
| `EMBER_CHILD_MAX_ROUNDS` / `EMBER_CHILD_MAX_TOKENS` / `EMBER_CHILD_MAX_TOOL_CALLS` / `EMBER_CHILD_TIMEOUT_SECS` | Per-worker budgets (defaults 20 / 200000 / 40 / 600; supervisor stops over-budget workers) |
| `EMBER_WORKFLOW_MAX_REWORK_ATTEMPTS` | P2 bounded-rework cap (default 3; exceeding it escalates the run to the operator) |
| `EMBER_WORKFLOW_TEST_TIMEOUT_SECS` | Wall-clock limit for one P2 workflow test command (default 1800; on timeout Ember attempts group termination (up to 0.5 s for PID publication and 2 s TERM grace), waits up to 2 s for output, then records failed evidence with exit `-1`. A blocked worker retains cleanup ownership and late output is discarded) |
| `EMBER_INGRESS_TOKEN` / `EMBER_INGRESS_TENANT` / `EMBER_INGRESS_DB` / `EMBER_INGRESS_ADDR` | P3 ingress service and the T01 slice-7 daemon listener (`ember daemon --http`, `--features http-ingress` builds): bearer token (required, ≥16 chars), tenant (default `staging`), legacy ledger DB path (imported as events at daemon startup), listen address — see [docs/P3.md](docs/P3.md) and [docs/DAEMON.md](docs/DAEMON.md) |
| `EMBER_WRITE_TIMEOUT_MS` / `EMBER_TURN_DEADLINE_SECS` | Bound on publishing one control-socket frame (default 10000 ms, clamped 1 ms..=60 s) and the TUI client's bound on an accepted turn that never reports how it ended (default 960 s, clamped 5 s..=24 h) — see [docs/DAEMON.md](docs/DAEMON.md) |

CLI flags `--workspace`, `--provider`, `--model`, `--permission-mode`,
`--fake`, `--once`, `--resume`, `--doctor`, `--models` override the above.

### Tool output and workflow logs

`read` validates UTF-8 and counts omitted lines while streaming. It retains
up to 60,000 characters of formatted output before its truncation notice.
`search` takes at most 1,000,001 bytes from each file and skips files that
exceed the 1,000,000-byte limit. `shell` consumes both streams concurrently
and retains up to 30,000 characters per stream with exact truncation counts.

Workflow test logs keep complete stdout and stderr on disk, in that order,
with the existing separator. Ember appends stderr to the staged stdout file,
then syncs the finished file and its directory ancestry before recording the
revision-bound evidence. Allow enough disk space for the full output and the
temporary stderr spool. On timeout, Ember drops the spool paths and publishes
a diagnostic in a fresh file.

The Rust helper `sys::process::output_with_timeout` was removed. Ember's
internal runners now stream output to a sink and keep the existing timeout
and process-group cleanup behavior.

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

## Roadmap

<p align="center">
  <img src="docs/diagrams/architecture-target.svg" width="680"
       alt="Target architecture: terminal and messaging channels feed the daemon event queue. The runner reads workflows, roles and runs from SQLite and applies approval gates.">
</p>

The goal is workflows that run until their target is met without anyone
watching them, and that you can pause, step through, or steer from your
phone. Three principles drive the design:

- **Verification lives in the workflow, not the thread.** An agent does
  one job and reports a structured result; the workflow graph decides
  what happens next (QA fails → GitHub issue → engineer → QA again, with a
  bounded rework cap).
- **Two kinds of agents.** *Workflow agents* are named roles (architect,
  engineer, QA…) with their own prompt, model, tools and permissions,
  started by the runner. *In-thread subagents* are cheap-model helpers any
  agent spawns for small tasks, to keep its own context and bill small.
- **Everything is data.** Workflows, roles, runs and events are database
  rows, so the TUI, Telegram and a future n8n-style visual editor are all
  views over the same tables. A per-run **step mode** pauses before each
  node so you can inspect output, edit a prompt and re-run.

| Milestone | Cards | What it delivers |
|---|---|---|
| M0 Quality | T00 ✅, T17 | Hardened base; Hermes decoupling |
| M1 Core | T01–T04 | Daemon + event queue, workflow tables, runner (auto/step), P2 gates as nodes |
| M2 Agents | T05–T07 | Roles, cheap scoped subagents, git worktree per agent |
| M3 Channels | T12–T13 | Two-way Telegram: plans, approvals, progress, pause/continue |
| M4 Tools | T08–T11 | Native SSH/logs/Docker, doc search, skill search, GitHub |
| M5 Evolve | T14–T15 | Opt-in self-improvement, `/evolve on\|off`, versioned and reversible |
| M6 Editor | T16 | Visual workflow editor |

Each card (implementation plan, technical requirements, design decisions,
acceptance tests) is in [docs/tasks/](docs/tasks/00-INDEX.md).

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

[Linux CI](.github/workflows/linux-ci.yml) runs formatting checks, locked
tests and a Linux file-descriptor inheritance check on pushes and PRs to
`development` and `main`. Run `./scripts/ci.sh` locally or
`EMBER_CI_MODE=native ./scripts/ci.sh --full` for the full gate.

On pushes to `main`, the [Release workflow](.github/workflows/release.yml)
checks and builds both platforms without publishing. Publishing via Actions
requires manual dispatch with `publish` enabled and `release` environment
approval. See [docs/RELEASES.md](docs/RELEASES.md) for the separate VPS
path and stable release approval for the exact SHA. Use one publisher per tag.

P4 TUI screenshot evidence: `./scripts/p4-shots.sh` drives the real
`--fake` binary under tmux and writes 24 PNGs (S1–S8 ×
80×24/120×40/200×50) plus a manifest to `shots/p4/`; it exits
non-zero on any missing/blank shot (T11), and `--verify` re-checks
an existing capture set.

### Contributor workflow with Pi (development only)

These are Pi instructions for working on Ember, not Ember runtime skills or
daemon workflows. Read [agent.md](agent.md) and the
[orchestrator guide](agent/skills/ember-orchestrator/SKILL.md). From the
checkout, run `pi --skill ./agent/skills` for one session. For persistent
use, copy all six `agent/skills/ember-*` directories as siblings under
`~/.agents/skills/` without overwriting existing directories, then run
`/reload` in Pi.

| Pi command | Role |
|---|---|
| `/skill:ember-orchestrator` | Coordinate the issue, approvals and integration |
| `/skill:ember-planner` | Map requirements to acceptance checks |
| `/skill:ember-designer` | Prototype visual or interaction changes |
| `/skill:ember-builder` | Implement the approved scope and add tests |
| `/skill:ember-reviewer` | Independently review the pinned diff |
| `/skill:ember-tester` | Verify acceptance in a clean detached worktree |

Example in Pi: `/skill:ember-orchestrator Plan Ember issue #123 and stop for approval`.
Delegation tools are required for separate role sessions; loading skills
alone does not create them. Get owner approval for the exact design before
building UX changes. After implementation, independent review must pass
before a different tester verifies the same pinned commit and tree. Repeat
both checks if the candidate changes. Merge into `development` only with
green CI on that head and explicit authorization.

License: Apache-2.0 (matching upstream Infinity).

### Interactive startup

The TUI plays a brief monochrome coal animation. Press any key to skip
or set `EMBER_NO_SPLASH=1` to disable it. Fake sessions, `NO_COLOR`,
`--once` and non-terminal output skip it. Brand glyphs use ASCII in
non-UTF-8 locales.
