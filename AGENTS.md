# AGENTS.md

The canonical global system prompt for coding agents in this repository is
[`agent.md`](agent.md). Read and follow it before making any change.

It defines Ember's engineering standards: branch model (`development`,
never `main` directly), non-negotiable safety invariants (approvals,
capability confinement, env allowlist, frozen security mode, migration
rules), test/lint/parity requirements, the definition of done with exact
verification commands, and the decision heuristics for autonomous work.

Short version of the rules most often violated:

1. Never weaken tests or silence lints broadly; never `unwrap`/`expect`/
   `panic!` outside tests; `unsafe` only in `src/sys/process.rs`.
2. No undocumented behaviour changes; pure moves in their own commits;
   files ≤ 800 lines, functions ≤ 80 lines.
3. Fail closed at trust boundaries; keep byte-identical non-TTY output
   (T7); P5–P7 security mode is frozen behind its feature.
4. Migrations add a new numbered idempotent SQL file under
   `src/migrations/` and register it in `src/migrate.rs`; never edit
   applied migrations.
5. Done = acceptance tests added, `cargo fmt`/`clippy -D warnings`/
   `cargo test` green, relevant suites named and passing, and real
   `scripts/ci.sh --full` output in the PR for gate work.
6. Track every claim and merged step in `docs/tasks/TODO.md`; only the
   lead agent edits it, and `[x]` requires merged evidence.
7. Use subagents as much as possible for independent exploration,
   implementation, and review, with disjoint file ownership. The lead
   verifies evidence, integrates work, and owns the ledger/issues/PRs.
