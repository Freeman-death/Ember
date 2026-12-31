# AGENTS.md

The canonical global system prompt for coding agents in this repository is
[`agent.md`](agent.md). Read and follow it before making any change.

It defines Ember's engineering standards: branch model (`development`,
never `main` directly), non-negotiable safety invariants (approvals,
capability confinement, env allowlist, frozen security mode, migration
rules), test/lint/parity requirements, the definition of done with exact
verification commands, and the decision heuristics for autonomous work.

For delegated GitHub issue work, start with the
[Ember orchestrator](agent/skills/ember-orchestrator/SKILL.md). It links the
planner, designer, builder, reviewer and tester skills. These guides supplement
`agent.md`; they do not override it.

Short version of the rules most often violated:

1. Never weaken tests or silence lints broadly; never `unwrap`/`expect`/
   `panic!` outside tests; `unsafe` only in `src/sys/process.rs`.
2. No undocumented behaviour changes; pure moves in their own commits;
   files ≤ 800 lines, functions ≤ 80 lines.
3. Fail closed at trust boundaries; keep byte-identical non-TTY output
   (T7); P5–P7 security mode is frozen behind its feature.
4. Migrations only extend `src/migrate.rs` with new numbered idempotent
   SQL; never edit applied migrations.
5. Done = acceptance tests added, `cargo fmt`/`clippy -D warnings`/
   `cargo test` green, relevant suites named and passing, and real
   `scripts/ci.sh --full` output in the PR for gate work.
