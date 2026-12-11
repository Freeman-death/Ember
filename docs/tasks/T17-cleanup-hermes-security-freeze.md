# T17 — Cleanup: Hermes decoupling and security-mode freeze

- **Milestone:** M0 (do first) · **Depends on:** — · **Blocks:** nothing, but de-risks everything
- **Size:** S

## Summary

Make Ember stand on its own while you still use Hermes day to day, and stop
spending effort on the security edition until the core engine works.

## Context (today)

- Defaults read Hermes paths: skills `~/.hermes/skills`
  (`src/config.rs:267`), API key from
  `~/.hermes/profiles/software-builder/.env` and `~/.hermes/.env`
  (`src/config.rs:320-321`).
- P5 (security mode) is partially implemented (`src/security*.rs`,
  `src/bin/ember-security-service.rs`); P6/P7 are plan-only docs.
- TUI screenshot pipeline (`scripts/p4-shots.sh`) is heavy for every change.

## Design decisions

- **D1 — Ember-native config home:** `~/.config/ember/` for `.env` and
  `config.toml`; skills in `~/.config/ember/skills` (or `<data-dir>/skills`
  for evolved ones, T15). Hermes paths are no longer defaults.
- **D2 — Import, don't share.** `ember import hermes [--skills] [--env]`
  copies skills (recording their source hash) and offers to copy the key.
  Ember never reads `~/.hermes` at runtime after import. *Rationale:* Hermes
  changes can't break Ember, and evolve mode (T15) can own its files.
- **D3 — Security mode behind a cargo feature** `security` (default off).
  Docs P5–P7 get a `Status: FROZEN` header pointing to this roadmap.
  Code stays, compiles, and its tests run only with the feature.
- **D4 — CI tiers:** `scripts/ci.sh` default = fmt + clippy + unit +
  integration; `--full` adds TUI screenshots and security tests.

## Implementation plan

1. Config path changes + deprecation warning when a Hermes path would have
   been used ("run `ember import hermes`").
2. Import command.
3. Cargo feature gating for security modules and binary.
4. CI tiers; README "Status" section rewritten around the P8 roadmap.

## Acceptance tests

- Fresh machine without `~/.hermes`: `ember --doctor` passes with
  `~/.config/ember/.env`.
- After `ember import hermes --skills`, deleting `~/.hermes/skills` doesn't
  affect Ember.
- `cargo build` (no features) doesn't compile security modules;
  `cargo test --features security` still passes.
