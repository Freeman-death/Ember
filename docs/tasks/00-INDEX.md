# Ember task roadmap — index

The T-card roadmap (T00 quality hardening, then T01–T17 feature
work) is tracked here. This index is the entry point referenced by
the frozen P5–P7 design docs.

## Status

| Card | Scope | Status |
|---|---|---|
| T00 | Quality hardening (no behaviour changes): baseline, lint/tooling, dedup primitives, migrations, large-file splits, env allowlist, `unsafe` audit, axum ingress, error sweep, tests/coverage, scope+docs | In progress on branch `t00-quality-hardening`; scorecard in [docs/QUALITY.md](../QUALITY.md) |
| T04 | Port P2 gates/evidence to the workflow runner | Placeholder card ([T04](T04-port-p2-gates-evidence.md)); not started — carries the per-node `env_allow` requirement from T00b A3 |
| T01–T17 | Feature work (daemon, workflow runner, tools, …) | Not started in this repo state; cards to be added here as they are picked up |

## Frozen areas

* **P5–P7 security mode is FROZEN** (`docs/P5.md`, `docs/P6.md`,
  `docs/P7.md`). In code it lives behind the cargo feature
  `security` (default off): `src/security*.rs` and the
  `ember-security-service` binary are excluded from default
  builds, and their tests (`p5_mode_scope`, `p6_catalog_skills`,
  `p7_service`) only compile with `--features security`.
  Unfreezing requires a new T-card and an explicit decision —
  do not grow the frozen surface incidentally.
