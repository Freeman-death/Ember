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
   (`src/workflow/`); a changed tree invalidates them.
5. **Self-update verifies before installing** (`src/update.rs`):
   release asset + checksum from the same release, SHA-256
   compare, then `--version` smoke check on the new binary
   with an allowlisted env.

## Child-process environment allowlist

Shell commands, background-job workers, workflow test commands and the
self-update smoke probe run with a cleared environment plus an explicit
allowlist (`src/sys/env.rs`):

* `PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `LANG`, `TERM`, `TMPDIR`,
  `TZ`, `PWD`, and any `LC_*` locale variable;
* exact names and `PREFIX_*` patterns listed in
  `EMBER_SHELL_ENV_ALLOW` (comma-separated).

**Behaviour change (T00):** this replaces the former denylist (strip
names containing `API_KEY`/`SECRET`/`TOKEN`/…). The denylist leaked any
secret whose name did not match the pattern; the allowlist is
deny-by-default, so `MY_WEIRD_KEY` and tomorrow's provider-key name cannot
leak. The cost is that build-tool variables which are not listed —
`CARGO_HOME`, `RUSTUP_HOME`, `NODE_ENV`, `NPM_CONFIG_*`, `GOPATH`,
`JAVA_HOME`, `VIRTUAL_ENV`, `PYTHONPATH` — are unset for child processes
even if the parent shell exported them. Extend the allowlist explicitly:

```sh
# Rust: cargo/rustup need their home dirs
export CARGO_HOME="$HOME/.cargo"
export RUSTUP_HOME="$HOME/.rustup"
export EMBER_SHELL_ENV_ALLOW="CARGO_HOME,RUSTUP_HOME"

# Node: pass NODE_ENV and every NPM_CONFIG_* variable
export NODE_ENV=test
export EMBER_SHELL_ENV_ALLOW="NODE_ENV,NPM_CONFIG_*"
```

Names are matched case-sensitively; `EMBER_SHELL_ENV_ALLOW` itself is not
inherited unless listed. Because the child environment is the model's
write target for `shell`, the allowlist is also the boundary for what a
prompt-injected command can read: keep it minimal.

Graph command nodes require a trusted host. The daemon enables them only
with `EMBER_WORKFLOW_COMMANDS=1` at startup. Review **all** published
workflows and who can start or edit them before enabling this option.
Commands run as the daemon user. Pinning the starting directory prevents
cwd substitution but does not sandbox shell instructions or restrict
absolute paths, network access or subprocesses. Never put secrets in
command text or print them to stdout or stderr. Logs persist locally and
the tail is visible to downstream nodes. The published workflow's
`settings.env_allow` extends the child allowlist for its command nodes.

Graph commands and legacy workflow tests filter each inherited name after
expanding grants. Even explicit grants and locale prefixes cannot pass
names containing secret markers such as `SECRET`, `TOKEN`, `PASSWORD`,
`CREDENTIAL`, the suffix `_PWD` or underscore-delimited `AUTH`, `KEY`,
`PAT` or `JWT`, regardless of case.
Both paths reject a global bare `*`. This extra check applies only to
workflow commands. It checks names, so keep sensitive values out of all
allowlisted variables.

Snapshot declarations and revision gates use the same trusted workspace
opt-in. Snapshot sources must stay beneath the pinned workspace. Git
snapshots include untracked and ignored files, so select the source carefully.
The owner socket lists gate requests alongside tool approvals. Treat the
prompt as untrusted workflow text. Check the run, branch, node, attempt,
revision and generation before deciding. The runner rejects a stale grant
even if the next snapshot contains identical bytes.

Workflow test commands have an additional wall-clock guard
(`EMBER_WORKFLOW_TEST_TIMEOUT_SECS`, default 1800s): on timeout the whole
process group is terminated and failed evidence with exit code `-1` and a
`timed out after Ns` log line is recorded.

## Mitigations by file

| Threat | Mitigation | Where |
|---|---|---|
| Path escape (`..`, symlinks, absolute) | Canonicalized-prefix confinement | `src/tools/local.rs` `resolve_inside` |
| Secret env leak to shell children | Allowlist (not denylist) env | `src/sys/env.rs` |
| Runaway shell/job processes | Process-group kill (TERM→KILL), pid probe | `src/sys/process.rs` |
| Approval replay / confused deputy | Bound hash over tool+args+thread+call id; audit log | `src/approver.rs` |
| Stale workflow approval | Revision-hash binding + use-time evidence recheck | `src/workflow/` |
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

## Workflow action gates

The host must keep the data directory private. Reviewers receive a
hash-verified copy and need explicit read permissions. A review records
the pinned agent's verdict. It cannot prove the agent inspected every
file. An actor label alone cannot authorize an action. Local promotion
rechecks evidence and the exact approval before installing the verified
tree. External authorization records have no network side effects.
