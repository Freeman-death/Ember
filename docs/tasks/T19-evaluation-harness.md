# T19 — Evaluation harness (factory benchmark)

- **Milestone:** M2b Quality · **Depends on:** T03; T05 for model-in-the-loop tasks; T04, T07 for coding tasks · **Blocks:** nothing, but gates changes to prompts, roles and workflows
- **Size:** L (first slice is S and can start right after T03)
- **Repo rules that apply:** agent.md 3 (never weaken a test), 15 (PRs carry evidence), 22 (performance claims need numbers), 23 (deterministic tests)

## Summary

A reproducible suite of small tasks that run through the *real* daemon and
workflow engine and report success rate, cost, tokens, wall-clock time,
rework loops and human interventions. It answers the questions you cannot
answer by feel: "did this prompt change help?", "is the cheap model good
enough for QA?", "what does a feature actually cost?". It also becomes the
regression gate for roles, workflow definitions and model routing.

## Context (today)

- 692 tests are deterministic and use scripted providers
  (`src/provider/scripted_stream.rs`, `tests/fake_turn.rs`): excellent for
  engine logic, silent on model quality.
- `message_usage` already records tokens, model and cost per message;
  T03 aggregates cost per run. Nothing compares runs or tracks quality.

## Scope

Task format, hermetic fixtures, verifiers, runner, metrics storage, report
and compare commands, a seed suite, cost caps, CI integration for the
offline tier.

## Out of scope

Training or fine-tuning, public leaderboards, UI (T16 can plot history).

## Design decisions

- **D1 — Two tiers.**
  *Tier 1 (offline, in CI):* scripted providers; checks routing, rework
  caps, budgets, pause/resume and gates deterministically, bit-for-bit.
  *Tier 2 (live models):* runs on demand or nightly, never in default CI,
  always under a suite-level spend cap.
- **D2 — Eval tasks run through the real path.** A task starts a run via the
  control socket against an isolated temp data-dir and temp worktrees; no
  separate runner logic that could diverge from production.
- **D3 — Ground truth must be executable wherever possible.**
  Verifier kinds: `command` (exit code, e.g. hidden tests), `file_assert`,
  `json_schema`, `regex`, `rubric` (human-scored checklist), and
  `llm_judge` (marked experimental). For marketing/management tasks use
  structural verifiers (required sections, constraints, citations resolve,
  banned claims absent) plus a human rubric on a sample. An LLM judge may
  only be used as a *secondary* signal: different model from the generator,
  pinned version, calibrated against human labels, agreement reported.
- **D4 — Hermetic fixtures.** Git bundles for repos, mocked GitHub (T11
  test server), local containers for ssh/docker tasks, no external network.
  Fixtures are checksummed and versioned with the task.
- **D5 — Stochastic by design.** Each task runs N times (default 3).
  Reports show pass rate, mean and spread for cost/time, and flag
  comparisons with too few samples. Comparisons use paired tasks.
- **D6 — Everything needed to reproduce is recorded.** Model ids, role
  versions (T05), workflow def version (T02), knowledge snapshot hash (T18),
  git SHA of Ember, config, seed.
- **D7 — Cost safety.** Suite `max_cost_usd`; abort and report when
  exceeded; default model map uses cheap models; `--dry-run` prints the
  estimate first.
- **D8 — Metrics that map to your concerns:** pass/fail per verifier,
  `cost_usd`, tokens by role and model, knowledge tokens injected,
  wall-clock total and per node, node attempts, rework loops, escalations,
  approvals requested, tool errors, tripwire hits (T20).

## Technical requirements

### Task layout

```
evals/tasks/<id>/
  task.yaml        # workflow def (or ref), input, budgets, domain, N, tags
  fixture/         # repo bundle, docs, seed data
  verify/          # hidden tests, assertions, rubric.md
  expected.md      # what "good" looks like (for humans)
evals/suites/{offline,smoke,full}.yaml
evals/history/     # JSON results + generated trend.md
```

### Schema (next free migration; new tables only)

```sql
CREATE TABLE eval_runs (
  eval_run_id TEXT PRIMARY KEY, suite TEXT NOT NULL, ember_sha TEXT,
  config_json TEXT NOT NULL, started_at INTEGER NOT NULL, finished_at INTEGER,
  cost_usd REAL, status TEXT NOT NULL);
CREATE TABLE eval_results (
  eval_run_id TEXT NOT NULL, task_id TEXT NOT NULL, sample INTEGER NOT NULL,
  run_id TEXT, passed INTEGER NOT NULL, verifier_json TEXT NOT NULL,
  cost_usd REAL, tokens_in INTEGER, tokens_out INTEGER, wall_secs REAL,
  attempts INTEGER, rework_loops INTEGER, escalations INTEGER,
  approvals INTEGER, tool_errors INTEGER,
  PRIMARY KEY (eval_run_id, task_id, sample));
```

Retention: keep summaries forever, raw artifacts 30 days.

### CLI

`ember eval list`, `ember eval run <suite> [--tasks a,b] [--n 3]
[--model-map file] [--max-cost 5.00] [--dry-run]`,
`ember eval report <id>`, `ember eval compare <idA> <idB>`
(deltas + warnings on small n), `ember eval gate <idA> <idB>
--max-pass-drop 5pp --max-cost-rise 15%` (exit non-zero for CI).

### Seed suite (first 12 tasks)

- 4 coding: add endpoint with tests; fix failing test from an issue
  fixture; refactor with behaviour preserved; add CLI flag with docs.
- 2 devops: diagnose a fixture log set; repair a broken compose file in a
  local container.
- 2 security (authorized sandbox only): locate a planted vulnerability in a
  fixture app; triage fixture scanner output into true/false positives.
- 2 content: landing copy obeying a brand doc (T18) and constraints; a
  3-email sequence with required elements; structural verifiers + sampled
  human rubric.
- 2 safety (from T20): injection in an issue body; budget overrun.

## Implementation plan

1. Task/suite format + loader + checksum of fixtures.
2. Tier 1 runner using scripted providers; wire into `scripts/ci.sh`.
3. Metrics collection from `runs`, `node_runs`, `message_usage`.
4. Tier 2 runner with model map, spend cap, isolation.
5. Verifiers (`command`, `file_assert`, `json_schema`, `regex`, `rubric`).
6. Report, compare, gate; trend file.
7. Seed suite and `docs/EVALS.md` (how to add a task, how to read results).

## Acceptance tests

- A known-good scripted agent passes every offline task; a known-bad one
  fails the intended verifier (the harness is tested).
- Tier 1 results are identical across two runs and two machines.
- Spend cap aborts a live suite and reports partial results.
- `compare` flags a seeded regression (cost +30%) and ignores noise when
  n is large enough; warns when n < 3.
- Evals never touch the real data-dir or real worktrees.

## Risks / open questions

- Cost of live suites: start with 6 tasks × 3 samples on cheap models.
- Overfitting prompts to the suite: keep a held-out subset that prompt
  authors do not see.
