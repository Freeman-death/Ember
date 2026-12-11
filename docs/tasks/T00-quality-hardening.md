# T00 — Quality hardening

Status: **Done** (landed through PR #16 / the D5 canonical history
replacement; measured scorecard in [docs/QUALITY.md](../QUALITY.md)).

> Provenance: no separate T00 card file was found in this repo or in
> the project vault when the cards were copied into `docs/tasks/`
> (2026-12-11). This stub records the delivered scope from
> `docs/QUALITY.md` and the commit history rather than reproducing a
> source card.

## Scope delivered

Quality hardening with no behaviour changes beyond the documented
exceptions in `docs/QUALITY.md` / README (child-env allowlist,
axum-based ingress internals, numbered migrations):

- Q1 measurable baseline (`scripts/quality.sh` + scorecard before
  snapshot at the pre-T00 tree, identical to old `ff571e3`)
- Q2 lint/tooling baseline (`deny.toml`, crate lints, `ci.sh` tiers)
- Q3 hand-rolled SHA-256 replaced by the `sha2` crate
- Q4 numbered schema migrations (`src/migrate.rs`)
- Q5 large-file / test-module splits
- Q6 shell env denylist → allowlist (`src/sys/env.rs`)
- Q7 `unsafe` audit (`src/sys/process.rs` wrappers)
- Q8 ingress on axum (pure `handle()` kept)
- Q9 `unwrap`/`expect`/`panic!` sweep outside tests; secret-redaction fixes
- Q10 properties, coverage and fuzz targets
- Q11 security mode frozen behind the `security` cargo feature

## Definition of done

Met on `development`: measured scorecard in `docs/QUALITY.md`,
suites green for default / `security` / `--all-features` feature
sets. Deferred residuals are listed in the "T00 complete" summary
in `docs/QUALITY.md`, each mapped to its follow-up T-card.
