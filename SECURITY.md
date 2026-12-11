# Ember security model

Threat model for the personal agent and its staging ingress.
The frozen P5–P7 security mode (feature `security`, default off)
has its own design docs (`docs/P5.md`–`docs/P7.md`); this file
covers the default build.

## Assets

* Provider credentials (`OPENROUTER_API_KEY` and `.env` fallbacks) —
  resolved in `src/config.rs`, never logged, never written to the repo.
* Workspace files (read/write/edit/shell confined to the workspace root).
* Approval integrity: a granted approval must bind the exact tool
  call the user saw.
* Durable state: conversation/job/memory ledgers in `ember.db`
  (exactly-once job delivery, restart/resume).
* Ingress secrets: `EMBER_INGRESS_TOKEN`, optional Telegram webhook
  secret; the callback ledger's exactly-once property.

## Trust boundaries

1. **Model output is untrusted.** Tool calls from the model are
   gated before execution: worker threads are read-only
   (`src/tools/local.rs` worker gate, fail-closed on store error),
   mutating tools need bound approval, and paths are confined to
   the workspace (`Workspace::resolve_inside`, symlink-aware on
   the existing prefix).
2. **Shell/job/workflow children are untrusted-adjacent.** They
   inherit an allowlisted environment only — `PATH, HOME, USER,
   LOGNAME, SHELL, LANG, LC_*, TERM, TMPDIR, TZ, PWD` plus
   operator-listed `EMBER_SHELL_ENV_ALLOW` entries
   (`src/sys/env.rs`). Unknown secret-shaped names
   (`MY_WEIRD_KEY`, future provider keys) cannot leak by name
   pattern. Shell timeouts kill the whole process group
   (`src/sys/process.rs`; grandchildren included, tested).
3. **The network boundary is `ember-ingress` only.**
   (`src/ingress.rs` on axum.) Every route except the Telegram
   webhook requires the bearer token (constant-time compare) and
   the configured tenant header; Telegram requires its secret
   header and never falls back to the generic token. Startup
   refuses tokens < 16 chars. Bodies are capped (413), slow
   clients are timed out, and callbacks are recorded exactly once
   per idempotency key — duplicates (incl. after restart) are
   no-ops, cross-tenant key reuse is a conflict.
4. **Approvals bind exactly.** The approver hashes
   (tool, args, thread id, tool-call id) (`src/approver.rs`); the
   prompt/audit show that binding, overlong args deny without
   prompting, and no-TTY is fail-closed. Workflow approvals
   additionally bind the exact artifact revision hash
   (`src/workflow.rs`); a changed tree invalidates them.
5. **Self-update verifies before installing** (`src/update.rs`):
   release asset + checksum from the same release, SHA-256
   compare, then `--version` smoke check on the new binary
   with an allowlisted env.

## Mitigations by file

| Threat | Mitigation | Where |
|---|---|---|
| Path escape (`..`, symlinks, absolute) | Canonicalized-prefix confinement | `src/tools/local.rs` `resolve_inside` |
| Secret env leak to shell children | Allowlist (not denylist) env | `src/sys/env.rs` |
| Runaway shell/job processes | Process-group kill (TERM→KILL), pid probe | `src/sys/process.rs` |
| Approval replay / confused deputy | Bound hash over tool+args+thread+call id; audit log | `src/approver.rs` |
| Stale workflow approval | Revision-hash binding + use-time evidence recheck | `src/workflow.rs` |
| Callback replay / duplicate effects | Idempotency ledger, transactional insert | `src/ingress.rs` |
| Token guessing / timing | Constant-time compare, ≥16-char startup refusal | `src/ingress.rs` |
| Slowloris / oversized bodies | Request timeout layer, `DefaultBodyLimit` | `src/ingress.rs` |
| Schema tampering / downgrade | Migration checksums, refuse future versions | `src/migrate.rs` |
| Unsafe FFI surprises | All `unsafe` confined to `src/sys/process.rs` with `// SAFETY:` invariants + tests | `src/sys/` |
| Vulnerable dependencies | `cargo deny`/`cargo audit` in CI (see `deny.toml`) | `scripts/ci.sh` |

## Known gaps (honest list)

* `security_service` (frozen, feature-gated) still uses the old
  hand-written HTTP parser (`read_request` in `src/ingress.rs`).
  It is not in default builds; replacing it is deferred until
  the security mode is unfrozen (Q11 freeze).
* Coverage is not yet measured in CI (`cargo llvm-cov` not part
  of the default tier; see `docs/QUALITY.md`). Property/fuzz
  testing is T00 Q10, still pending.
* `cargo deny` allows narrow per-crate license exceptions for
  transitive crates outside the permissive families
  (BSL-1.0, MPL-2.0, CC0-1.0, CDLA-Permissive-2.0) — listed in
  `deny.toml` with reasons. Five transitive advisories remain
  as *warnings* (unmaintained/unsound, e.g. `lru`); zero
  vulnerabilities at last audit. Re-run `cargo audit` to confirm.
* Approvals are only as strong as the terminal/UI showing them;
  a compromised local process running as the same user is out
  of scope (local-first, single-user threat model). The shell
  tool, when approved, is arbitrary code execution by design —
  the boundary is the approval, the env allowlist, workspace
  cwd, and the timeout/group-kill.
