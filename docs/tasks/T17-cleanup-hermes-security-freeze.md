# T17 — Cleanup: Hermes decoupling and security-mode freeze

- **Milestone:** M0 (do first) · **Depends on:** — · **Blocks:** nothing, but de-risks everything
- **Size:** S
- **Status: DONE.** Security-mode freeze (plan step 3, T00 Q11:
  `security` cargo feature, default off), CI tiers (plan step 4:
  `scripts/ci.sh` default vs `--full`, incl. the T00d tmux hard-fail),
  and the Hermes half (plan steps 1–2): Ember-native defaults in
  `src/config.rs` (key: `OPENROUTER_API_KEY`, `EMBER_ENV_FILE`,
  `~/.config/ember/.env`, `./.env`; skills: `EMBER_USER_SKILLS_DIR`,
  else `~/.config/ember/skills`), `ember import hermes [--skills]
  [--env]` (`src/import_hermes.rs`, `src/cli/import_cmd.rs`), and
  `ember --doctor` deprecation warnings when a key/skills exist only
  under `~/.hermes`. `scripts/hostwatch_push.py` was migrated to
  `~/.config/ember/hostwatch-push.env` (override `HOSTWATCH_PUSH_ENV`)
  in the same change — it no longer reads the Hermes home.

## Summary

Make Ember stand on its own while you still use Hermes day to day, and stop
spending effort on the security edition until the core engine works.

## Context (at card creation)

- Defaults read Hermes paths: skills `~/.hermes/skills`, API key from
  `~/.hermes/profiles/software-builder/.env` and `~/.hermes/.env`.
  (Superseded by steps 1–2 above; kept as the decoupling rationale.)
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
   been used ("run `ember import hermes`"). — ✅ DONE (`src/config.rs`
   Ember-native resolution; `ember::import_hermes::deprecation_hints`
   wired into `ember --doctor`, warning only, never printing a key).
2. Import command. — ✅ DONE (`ember import hermes [--skills] [--env]`;
   copies only validated `SKILL.md` files, records source body hashes
   in `hermes-import.json`, writes the key to `~/.config/ember/.env`
   with mode `0600`, never overwrites existing skills/key).
3. Cargo feature gating for security modules and binary. — ✅ DONE (T00 Q11).
4. CI tiers; README "Status" section rewritten around the P8 roadmap.
   — ✅ DONE (`scripts/ci.sh` tiers; README status/roadmap sections).

## Acceptance tests

- Fresh machine without `~/.hermes`: `ember --doctor` passes with
  `~/.config/ember/.env`. — ✅ MET (unit: planted sentinel Hermes
  `.env` files are ignored, `config::tests::key_resolution_*`;
  manual: fresh temp HOME, key only in `~/.config/ember/.env` →
  `openrouter_key: present`, no warnings).
- After `ember import hermes --skills`, deleting `~/.hermes/skills` doesn't
  affect Ember. — ✅ MET (unit:
  `import_hermes::tests::import_skills_copies_only_skill_files_and_survives_source_removal`;
  manual: import, delete fake `~/.hermes`, doctor still passes with
  no warnings).
- `cargo build` (no features) doesn't compile security modules;
  `cargo test --features security` still passes. — ✅ MET.
