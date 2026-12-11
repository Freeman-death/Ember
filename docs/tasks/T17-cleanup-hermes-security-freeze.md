# T17 — Cleanup: Hermes decoupling and security-mode freeze

- **Milestone:** M0 (do first) · **Depends on:** — · **Blocks:** nothing, but de-risks everything
- **Size:** S
- **Status: OPEN — partially delivered.** Done: security-mode freeze
  (plan step 3, T00 Q11: `security` cargo feature, default off) and CI
  tiers (plan step 4: `scripts/ci.sh` default vs `--full`, incl. the
  T00d tmux hard-fail). **Not done (the Hermes half):** plan steps 1–2 —
  `src/config.rs:267` still defaults skills to `~/.hermes/skills` and
  `src/config.rs:320-321` still read the API key from
  `~/.hermes/profiles/software-builder/.env` / `~/.hermes/.env`; there is
  no `ember import hermes` command. This card stays open until the
  Hermes decoupling is actually delivered — do not mark it done on the
  strength of the security freeze alone.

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
   been used ("run `ember import hermes`"). — **NOT DONE** (see Status).
2. Import command. — **NOT DONE**.
3. Cargo feature gating for security modules and binary. — ✅ DONE (T00 Q11).
4. CI tiers; README "Status" section rewritten around the P8 roadmap.
   — ✅ DONE (`scripts/ci.sh` tiers; README status/roadmap sections).

## Acceptance tests

- Fresh machine without `~/.hermes`: `ember --doctor` passes with
  `~/.config/ember/.env`. — **NOT MET** (Hermes `.env` paths are still
  read at `src/config.rs:320-321`).
- After `ember import hermes --skills`, deleting `~/.hermes/skills` doesn't
  affect Ember. — **NOT MET** (no import command; skills still default
  to `~/.hermes/skills` at `src/config.rs:267`).
- `cargo build` (no features) doesn't compile security modules;
  `cargo test --features security` still passes. — ✅ MET.
