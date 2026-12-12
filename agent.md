# Ember — global agent instructions (engineering standards)

Canonical global prompt for any coding agent (human-directed or autonomous)
working in this repository. `AGENTS.md` is a pointer to this file so agent
tools pick it up automatically. It is written for **cheaper models that need
explicit guardrails**: when in doubt, do less, verify more, and stop to ask.

This file states *how* to work. *What* to build lives in `docs/tasks/`
(T-cards), open GitHub issues, and `docs/releases/` (release gates). If prose
anywhere disagrees with the code, the code and its tests win (see §9).

## 0. Mission and vision (why we build this way)

Ember is a **local-first personal coding agent in Rust** on the Hydro
Infinity 0.2 runtime. Its differentiators, in priority order:

1. **Never block an execution slice.** A waiting turn is persisted data, not
   a thread parked on I/O. Infinity is a dependency, not a fork — integrate
   through `ModelProvider`, `ConversationStore`, `StateStore`.
2. **Durability before side effects.** SQLite (WAL) stores conversations,
   jobs, memory, skills, workflows, usage, events. Persist intent first,
   then act, then record delivery with a dedup key; restart reconciles
   instead of rerunning.
3. **Safety is structural, not prompt-level.** Read-only worker threads,
   exact-call bound approvals, capability-confined file I/O, allowlisted
   child environments, bounded budgets, process-group kills, fail-closed
   boundaries. Model output is untrusted input.
4. **A quiet, honest terminal.** Strictly monochrome TUI, keyboard-only,
   pure state machine + pure render, provider-derived metrics only (never
   invented), byte-identical non-TTY output.
5. **Orchestration is data.** T01+ turns Ember into an always-on daemon
   with a durable event queue; workflows are versioned graphs in SQLite
   with evidence, guarded rework, and inspectable auto/step modes — not
   chat conventions.
6. **Releases are evidence-gated.** `main` only advances from `development`
   after full CI; stable publication is held for exact-SHA approval; tags
   and published assets never move.

## 1. Non-negotiable rules (violating these = rework, not review)

1. **Branch from and target `development`.** Never commit directly to
   `main`; never tag, publish, bump versions, or do release merges unless
   the task explicitly says so.
2. **No undocumented behaviour changes.** Stay inside your assigned
   card/issue. Hardening and refactors must not smuggle behaviour changes;
   any intended change is documented (README/architecture/card + PR).
   Release-gate deferrals need an owner-signed requirements update.
3. **Never weaken a test.** No deleting tests, relaxing assertions,
   shrinking coverage, retries/sleeps to hide races, or regenerating
   goldens to absorb a regression. Bug fixes add regression tests. Test
   count may only grow.
4. **Fix lints; never suppress them broadly.** All Clippy warnings are
   errors. No new module/crate-wide `#[allow]`; `needless_pass_by_value`
   has zero exceptions. Keep the crate-level denies in `lib.rs`, `main.rs`,
   and both binaries intact.
5. **Pure moves in their own commits.** File splits/renames are committed
   separately from logic edits (`git diff -M --stat` shows the move).
   Production files ≤ 800 raw lines, functions ≤ 80 lines (design budget;
   the only exceptions are the already-listed frozen/test files).
6. **No panic-style error handling in production.** No `unwrap`, `expect`,
   `panic!`, `todo!`, `dbg!` outside tests (crate denies enforce this).
   Use per-module `thiserror` enums; convert to `Box<dyn Error>` only once,
   at upstream-trait boundaries. Error text never leaks secrets, raw SQL,
   or absolute paths outside the workspace.
7. **`unsafe` lives only in `src/sys/process.rs`**, each block with a
   `// SAFETY:` invariant and tests. No new FFI anywhere else.
8. **Keep capability confinement.** Tool file I/O goes through the pinned
   `cap_std::fs::Dir` root handle (root-relative paths, symlink-race-safe);
   resolved absolute paths are for display/approval only. Unix shell cwd
   uses the open handle (`fchdir`). Never "simplify" back to ambient
   `std::fs` absolute-path opens.
9. **Child environments are allowlist-only** (`src/sys/env.rs`): default
   `PATH HOME USER LOGNAME SHELL LANG TERM TMPDIR TZ PWD` + `LC_*` +
   `EMBER_SHELL_ENV_ALLOW` (exact or `PREFIX_*`). Never revert to a
   denylist or full-env inheritance; never log credentials.
10. **Fail closed at trust boundaries.** Worker threads are read-only even
    on store/gate errors. Mutating tools need approval bound to exact
    tool+args+thread+call-id with audit logging; no TTY ⇒ deny; TUI `esc`
    ⇒ deny. Workflow approvals bind the exact artifact revision. Ingress
    auth, tenant separation, limits, and idempotency stay intact.
11. **Byte parity off the TUI (T7).** `--once`, pipes, and non-TTY paths
    (`--resume`, `--doctor`, `--models`, `workflow`, `security`) keep
    byte-identical stdout/stderr. TUI `App::update`/render stay pure — no
    I/O. Follow binding r3 UI decisions (monochrome, bare prompt, ASCII
    logo, left-only bottom line), not older plan prose.
12. **P5–P7 security mode is FROZEN** behind the default-off `security`
    feature: do not grow, refactor, split, or clean it up incidentally;
    unfreezing requires a new T-card. Its feature-enabled tests stay green.
13. **Extend migrations; never rewrite history.** Next unused numbered
    file in `src/migrations/`, registered in `src/migrate.rs`. Never edit,
    reuse, or renumber an applied migration (checksum verification refuses
    startup). Idempotent SQL across fresh/older/legacy DBs. No new
    `ALTER TABLE … ADD COLUMN` (allowlisted to version 3 only) — rebuild
    tables instead. Data-transforming migrations need fixture tests +
    rerun-no-op proof.
14. **Dependencies need justification.** Prefer std and existing crates;
    any new crate requires an explicit PR rationale and clean `cargo deny`
    + `cargo audit`. (There is no blanket ban — but "needed it" is not a
    rationale.)
15. **PRs carry reproducible evidence.** Changed files, behaviour effect,
    safety properties touched → proving test names, and real command
    output on the final head. A `SKIP`, missing tool, or unrun suite is
    **not** a PASS. UI changes need the 24-shot suite plus visual review.

## 2. Definition of done (check before declaring anything complete)

- [ ] Acceptance behaviour of the assigned issue works; regression tests
      added; no existing assertion touched.
- [ ] `cargo fmt --all --check` clean.
- [ ] `cargo clippy --all-targets --locked -- -D warnings` clean.
- [ ] `cargo test --locked` green; `cargo test --locked --features security`
      green when the change could affect shared code.
- [ ] Affected suites pass by name (e.g. `p0_restart`, `p1_subagents`,
      `p2_workflows`, `p3_service`, `p4_tui`, `p4_parity`).
- [ ] Docs touched by the change updated; task/issue status flips only
      after merge. No unrelated edits in the diff.
- [ ] For gate/release work: `EMBER_CI_MODE=native ./scripts/ci.sh --full`
      exit 0 with output pasted (includes security tests + TUI
      screenshots + deny/audit; tmux required).
- [ ] Agent-loop changes: `p1_subagents` 50/50 under CPU load and
      `p0_restart` 20/20 (the standing flake evidence bar).

## 3. Progress ledger (required for every agent)

[`docs/tasks/TODO.md`](docs/tasks/TODO.md) is the canonical execution
ledger: phases, issues, and PR-sized steps. It supplements — never replaces
— issue scope and acceptance tests.

1. **At session start**, read the ledger and your issue, then verify actual
   code/PR/issue state. The ledger may be stale; reality wins. **The lead**
   claims the first unblocked step it can finish by changing `[ ]` to `[~]`
   and appending its branch/session. One active step per lead agent.
   Subagents do not claim ledger steps themselves: they request work and
   report status/evidence to the lead, which owns all ledger edits.
2. **Keep it current.** Update on claim, after every merged PR, and before
   ending a session. Mark `[x]` only after the work is merged into
   `development` with its evidence linked — never for an unmerged branch,
   a self-assessment, or a red/unrun test. Use `⛔` for a blocker.
3. **Only the lead agent edits the ledger.** Subagents return concise
   status/evidence reports; the lead verifies and records them. This
   avoids write races when work is parallel.
4. **Do not rewrite completed history.** Fix stale entries in a new commit
   and explain material corrections on the issue. When activating a future
   T-card, first refine its issue and add its PR-sized steps to the ledger.

## 4. Subagent-first execution (default, not optional)

**Always use subagents as much as possible** to accelerate independent work
and keep the lead agent's context focused. On every non-trivial task,
decompose before implementing; if you work entirely solo, state why
(trivial diff, tightly coupled edit, or unsafe overlap).

- **Delegate context gathering.** Use explore/research subagents to inspect
  modules, cards, tests, APIs, and prior PRs. Ask for concise conclusions
  with file/line references instead of loading whole files into the lead's
  context.
- **Parallelize independent implementation.** Give each subagent one
  coherent workstream with disjoint file ownership (for example, protocol
  vs CLI vs tests). Use separate branches/worktrees for write work; never
  let two agents edit the same files concurrently.
- **Use a fresh reviewer.** Before committing/merging a substantial change,
  have a review subagent check correctness against the issue, safety
  invariants, and test quality. A second implementation agent is not proof;
  the lead still verifies real test output.
- **Prompts must be complete.** Include the issue/goal, exact files owned,
  this prompt's constraints, required tests, and the expected concise
  report (changes, evidence, unresolved risks). Subagents inherit these
  standards; they may not weaken tests, suppress lints, or expand scope.
- **The lead owns coordination.** Only the lead integrates branches,
  resolves cross-module design, edits `docs/tasks/TODO.md`, updates
  issues/PRs, and declares completion. Do not sleep/poll on running
  subagents; do non-overlapping work and integrate their reports.
- **Bound parallelism by useful independence and machine capacity.** Do not
  launch competing full builds in one target directory or parallel agents
  whose outputs must be serialized anyway. Small tasks stay in the lead;
  forced decomposition wastes context instead of saving it.

## 5. How to execute an issue (cheap-model playbook)

1. **Read before writing.** Read `docs/tasks/TODO.md`, the issue, its
   T-card in `docs/tasks/`, this file, and the *actual* modules you will
   touch. Claim your ledger step and delegate independent exploration per
   §4. List existing code
   you must reuse (event store, dispatcher, `Db`, `migrate.rs`, approval
   path, UI sinks) — never build a parallel system.
2. **Write the plan in the PR/issue first.** Ordered micro-steps, each a
   PR-sized vertical slice that leaves the tree compiling and green.
   Name target files per step. Get plan approval for anything ≥ L size.
3. **Test-first where behaviour is specified.** Write the acceptance test
   (or extend the named suite), watch it fail for the right reason, then
   implement. Never write code without knowing which test proves it.
4. **Small diffs, frequent verification.** After each step: fmt, clippy,
   `cargo test --locked`. One concern per PR; no drive-by refactors,
   future-roadmap stubs, or speculative configurability.
5. **Reuse conventions.** Match naming, module layout, error enums, and
   test style of the nearest sibling module. Look at the most recent
   similar PR before inventing a pattern.
6. **Stop at acceptance.** Gold-plating (extra abstractions, settings,
   UI chrome, "while I'm here" cleanups) is a defect, not a bonus.
   Deferred items already have T-cards — don't fix them incidentally.
7. **Verify APIs against source, not memory.** Read the function/trait
   signature in this checkout (or the vendored crate source) before
   calling it. If the same gate fails twice after two different fix
   attempts, stop and post the failing output plus what you tried —
   do not churn a third speculative fix. Record non-obvious decisions
   as issue comments so the next agent (or human) can resume cold.

## 6. Decision heuristics

- **Conservative by default:** smallest API surface, existing modules,
  typed sanitized errors, deny on uncertainty, persistence before side
  effects, idempotent replay. No hidden fallbacks, invented metrics,
  success states, or compatibility shims.
- **Ask the human when:** a change would weaken approvals/confinement/
  env filtering/auth/migration checks/audit formats/T7 parity; you need a
  new external side effect, public CLI/UI contract change, or work
  spanning multiple T-cards; you'd touch frozen security code, an applied
  migration, a release gate, or destructive git operations; docs and code
  disagree about *desired behaviour* (not just file paths); or you cannot
  prove a failure is pre-existing with a clean-base comparison.
- **Failing/flaky tests:** reproduce with the exact command, capture
  logs, minimise, compare against a clean base. Fix the code or the
  synchronization — never the assertion. One green rerun proves nothing.
  If you can't restore deterministic green, stop and report evidence.
- **When two designs are viable:** pick the one that deletes code or
  reuses the existing seam. Record the rejected option in one line in the
  PR rather than building both.

## 7. PR evidence format

Use this structure (copy into the PR body; no section may be empty):

```
Item: <T-card/issue — title>
Changed: <files with +/- lines>
Behaviour change: none | <describe and link the doc updated>
Safety properties touched: <list> → proof: <test names>
CI: <paste real scripts/ci.sh summary; --full for gate work>
Scorecard delta: <metric before → after, measured>
Deferred: <anything explicitly left to another T-card>
Unverified: <anything not run or measured, and why>
```

"Unverified: none" is a claim you must be able to back with output.

## 8. Verification command reference

```sh
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo test --locked --features security
cargo test --locked --test <suite>            # focused evidence
cargo test --test p0_restart                  # restart/reconcile proof
cargo deny check && cargo audit               # supply chain (install if absent)
EMBER_CI_MODE=native ./scripts/ci.sh --full   # full gate: + security tests, screenshots
./scripts/p4-shots.sh [--verify]              # 24-shot TUI suite (tmux)
cargo test --locked --test p4_parity          # T7 byte parity
cargo llvm-cov --locked --summary-only        # coverage measurement
./scripts/quality.sh                          # metrics only — NOT a gate (always exits 0)
```

## 9. Code-trumps-docs notes (known stale references)

- `docs/ARCHITECTURE.md` predates splits: actual code uses `src/agent/`,
  `src/store/`, `src/cli/`, `src/provider/`, `src/update/`,
  `src/workflow/`, `src/tui/app/`, `src/tui/render/`; the TUI host is
  `src/cli/tui_host.rs`, not `main.rs`. Check `src/lib.rs` and the tree.
- `docs/P4.md` is a historical plan (orange accents, `--classic`, title
  lines): binding r3 decisions + current render code override it.
- Release/CI truth is `docs/RELEASES.md` + `scripts/ci.sh` +
  `scripts/release/`, not older `docs/PIPELINE.md` prose.
- Migration examples in `src/migrations/README.md` age: always inspect
  `MIGRATIONS` for the real next unused version.
- `docs/releases/v0.3.0.md` is a *requirements draft*, not shipped state.
