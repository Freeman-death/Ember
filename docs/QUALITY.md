# Quality scorecard (T00)

Maintained by `scripts/quality.sh`. The **before** column is the baseline
at `ff571e3` (branch point for T00); each Q-item PR/batch appends an
**after** snapshot below and updates the summary table. Metrics are
measured, not estimated: coverage / cargo-deny / cargo-audit say
"not measured" when the tool is not installed.

## T00 complete — summary (T00/T00b/T00c/T00d, measured 2026-12-11 on `development`)

| Dimension | Measured result |
|---|---|
| Tests | 259 tests listed (default features) / 342 (`--features security`, same for `--all-features`) on this darwin host; 260 passed on Linux in GitHub Actions Linux CI run 48774483563 (PASS 2026-12-11, incl. the Linux-only D2 fd test). `EMBER_CI_MODE=native ./scripts/ci.sh --full` PASS: fmt + clippy `-D warnings` + default tests + `cargo deny check` + `cargo audit` + `--features security` tests + TUI screenshots (re-run at D5 on the final head) |
| Security | `cargo deny` PASS, `cargo audit` PASS (exit 0, 5 allowed warnings — see Summary below); 0 `unwrap`/`expect`/`panic!` outside tests; `unsafe` only in `src/sys/process.rs` (each block `// SAFETY:` + tested) plus one string literal; child env is allowlist-only and fail-closed (README "Child-process environment") |
| Error handling | Typed per-module errors throughout; `SessionError` typed enum replaces `Box<dyn Error>` in the agent session/children APIs. `Box<dyn Error>` remains only at upstream-trait-forced boundaries (6 `Tool::execute` impls, `ModelProvider` impls, `ThreadConfigSource::resolve`), converted once at those boundaries |
| Maintainability | Files >800 lines (raw `wc -l`): only frozen `security.rs` (1694) + `security_service.rs` (1283) and test-only `tools/local_tests.rs` (809). Functions >80 lines (brace scan re-measured 2026-12-11): exactly 4, all frozen-feature (below). `clippy::needless_pass_by_value` denied with 0 allowed exceptions |
| Scope | T00/T00b/T00c: no behaviour changes beyond the documented exceptions (Q6 env allowlist — including the +44 B shell-tool description visible in the S4 screenshot diff below — axum ingress internals, numbered-migrations framework, A4 workflow-test timeout). T00d D2 is confinement hardening with no intended behaviour change (shell spawn now fails closed if the cwd fd duplicate fails, instead of ever spawning unconfined) |

TUI screenshot suite: PASS — 20/24 identical, 4 expected diffs (listed), tmux 3.8a, 2026-12-11

Screenshot comparison (D1): goldens were regenerated at the
pre-T00 commit `c1fe52b` (tree-identical to `ff571e3`,
`7e98f334…`) with `P4_SHOTS_DIR` pointed at a scratch directory,
and compared byte-for-byte (PNG SHA-256 + plain-text twins)
against the `ci.sh --full` captures on `development`
(Python 3.14.6, Pillow 12.3.0, tmux 3.8a). Expected diffs, and
only these:

- `s4-context-{80x24,120x40,200x50}` — Tool definitions
  5,717 B → 5,761 B (+44 B = T00 Q6 shell-tool description
  109 → 153 chars), with the resulting percentage/headroom
  knock-on figures only; layout and all other rows identical.
- `s3-approval-120x40` — bottom-line thinking timer
  `0:00.5` → `0:00.6` only; live-capture tick nondeterminism
  (a second capture of the same tree matched the golden there,
  21/24, and two current-tree captures differ only at this spot).

No screenshot regressions were found, so no regression fix/test
commit was needed. `shots/` is gitignored and the harness has no
golden-update mechanism (its contract is non-blank PNGs +
on-screen markers, `--verify`), so no golden images were
committed or updated. `scripts/ci.sh --full` now fails hard
when tmux is missing (naming the tool and how to install it);
only `EMBER_ALLOW_SKIP_TUI=1` skips, printing a warning banner.

### Remaining exceptions

- **Frozen security files** — `src/security.rs` (1694 lines) and
  `src/security_service.rs` (1283) are the only production files
  >800 lines, and all 4 remaining functions >80 lines are in the
  frozen `security` feature: `security.rs validate_parsed_manifest`
  (~157, cohesive manifest validation), `security_catalog.rs
  validate_entry` (~113) and `parse_catalog_bytes` (~92, catalog
  parsing), `bin/ember-security-service main` (~84, binary entrypoint
  wiring). Reason for every one: untouched by design while the
  P5–P7 security mode is frozen behind `--features security`.
- **TTY coverage gaps** — merged subprocess-profile coverage
  measured at B5 (see below) remains near-zero on TTY/live paths:
  `cli/tui_host.rs` 0.83%, `cli/snapshots.rs` 0%, `picker.rs` 0%,
  `cli/models.rs` 0% (needs a live provider), `cli/repl.rs` 34.06%
  (piped run only). The D1 tmux screenshots exercise the TUI
  visually but do not count as llvm-cov coverage.
- **Non-unix shell cwd fallback** — without unix fd-based
  `fchdir`, the shell tool falls back to the resolved display
  path (`current_dir`); documented residual, unchanged by T00d.
- **Linux CI gate** — `detach_at_dir_dup_fd_not_inherited_by_child`
  is `#[cfg(target_os = "linux")]`, so it cannot run on the darwin
  closeout host. Closed by T00d follow-up: `.github/workflows/linux-ci.yml`
  (ubuntu-latest, fmt + full test suite + the named fd test, on push/PR
  to `main`/`development`) — run 48774483563 PASS 2026-12-11
  (260 passed / 0 failed on Linux; fd test `ok` in both the suite and
  its named step). The first Linux run exposed a compile error
  (E0716, temporary borrowed in the cfg-linux test — never compiled on
  macOS), fixed in `031da89` without weakening the assertion.

### Deferred items (one line each, mapped to their T-card)

- Frozen `security.rs`/`security_service.rs` splits and the
  `read_request` hand parser go with unfreezing/deleting the
  security feature → T17 cleanup (Hermes decoupling, security freeze).
- workflow test-command cwd is path-based (`workflow/mod.rs:279`, Ember-owned snapshot dir) → T04 command nodes.
- TTY/live-provider/binary coverage harness (`cli/tui_host.rs`,
  `cli/snapshots.rs`, `picker.rs`, `cli/models.rs`, `cli/repl.rs`,
  ingress serve path) → T01 daemon/TUI-client rewire.
- Non-unix (fd-less) shell-cwd confinement → T08 native DevOps tools.
- `Box<dyn Error>` at upstream trait boundaries (`Tool::execute`,
  `ModelProvider`, `ThreadConfigSource::resolve`) → T03 workflow
  runner / T05 agent roles, when those execution seams are rebuilt.
- Ingress folded into the daemon as an optional HTTP listener
  (with its serve-path coverage) → T01 daemon event queue.

## Summary

| Metric | Before (ff571e3) | After (T00b B5) |
|---|---|---|
| Files > 800 lines (src/) | 12 | Raw `wc -l`: only frozen `security.rs` 1694 + `security_service.rs` 1283 and test-only `tools/local_tests.rs` 809 exceed 800. Post-B5 follow-ups split `workflow/mod.rs` 888→761 (`workflow/errors.rs`), `ingress.rs` 1548→605 (`ingress_tests.rs` + `ingress_serve.rs`), `tools/local.rs` 921→728 (`tools/workspace.rs`; production was 918 — the old cfg(test) cut mis-measured it via the line-46 hook field) |
| Functions > 80 lines (brace scan, advisory) | see before block | 4 remain, all frozen-feature (`security.rs validate_parsed_manifest`, 2× `security_catalog`, `bin/ember-security-service main`); the 8 non-frozen B5 exceptions were extracted into named helpers post-B5 (store recall/append, picker, ingress serve loop, bin main, tool executes, `do_shell`) |
| unwrap/expect/panic! outside tests | 25 | 0 (deny lints in lib/main/bin crates) |
| unsafe sites | see before block (9 real + 2 string/comment mentions) | only `src/sys/process.rs` (4 blocks, each `// SAFETY:` + tested) + 1 string literal |
| cargo clippy -D warnings | PASS | PASS (`cargo clippy --all-targets --locked` and `--all-features`, both `-D warnings` clean); selective pedantic deny now includes `clippy::needless_pass_by_value` (enabled in lib/main/bin crates, 0 sites allowed exceptions — see B5 block) |
| cargo deny / audit | not measured (not installed) | PASS / PASS (`cargo deny check` exit 0; `cargo audit` exit 0 with 5 allowed warnings) |
| coverage | not measured (cargo-llvm-cov not installed) | overall 75.97% lines merged (12,641 lines; default features). ingress 86.18% → **95.74%**, tools/local 86.39% → **95.50%** (85% targets met at `d1dedcb` already; B5 fault-injection tests widened the margin; T00 was 83.0%/83.0%). Binary crate measured by merged subprocess profiles: main.rs 91.30%, cli/ aggregate 39.88% (9 files; tui_host/models/snapshots ≈0% — TTY/live-provider paths, see B5 block), main+cli 41.84%, bin/ember-ingress 37.89% |
| Tests listed | 260 | 259 default features / 342 with `--all-features` on darwin (256/339 at B5; +2 post-B5: shell-cwd swap race, `detach_at_dir` chdir; +1 T00d D2 `detach_at_dir_survives_handle_drop` on unix hosts, plus 1 Linux-only fd-inheritance test on Linux) |

## Before — ff571e3 baseline (`scripts/quality.sh` output)

# Ember quality scorecard

Generated: 2026-12-10 23:21 UTC
Commit: ff571e3 (t00-quality-hardening)

## Largest files (src/, lines)
```
    3203 src/store.rs
    1850 src/main.rs
    1775 src/update.rs
    1694 src/security.rs
    1634 src/agent.rs
    1434 src/tui/render.rs
    1413 src/provider/mod.rs
    1346 src/tui/app.rs
    1283 src/security_service.rs
     923 src/workflow.rs
     903 src/provider/openrouter.rs
     900 src/tools/local.rs
     765 src/approver.rs
     651 src/security_catalog.rs
     489 src/ingress.rs
```

Files > 800 lines:
      3203 src/store.rs
      1850 src/main.rs
      1775 src/update.rs
      1694 src/security.rs
      1634 src/agent.rs
      1434 src/tui/render.rs
      1413 src/provider/mod.rs
      1346 src/tui/app.rs
      1283 src/security_service.rs
       923 src/workflow.rs
       903 src/provider/openrouter.rs
       900 src/tools/local.rs

## Functions > 80 lines (brace-depth scan, advisory)
src/agent.rs:503 supervisor_loop ~146 lines
src/agent.rs:771 start ~116 lines
src/agent.rs:1021 context_breakdown ~84 lines
src/agent.rs:1132 drive_turn ~141 lines
src/bin/ember-ingress.rs:75 main ~111 lines
src/bin/ember-security-service.rs:83 main ~86 lines
src/main.rs:100 parse_cli ~99 lines
src/main.rs:259 run_doctor ~103 lines
src/main.rs:445 refresh_tui_snapshots ~109 lines
src/main.rs:609 run_tui ~328 lines
src/main.rs:1026 run_repl ~197 lines
src/main.rs:1224 run_async ~102 lines
src/main.rs:1345 run_workflow_cli ~149 lines
src/main.rs:1501 run_security_cli ~247 lines
src/picker.rs:94 pick_terminal ~84 lines
src/provider/mod.rs:670 stream ~334 lines
src/provider/openrouter.rs:387 invoke_model ~147 lines
src/security.rs:789 validate_parsed_manifest ~157 lines
src/security_catalog.rs:283 validate_entry ~113 lines
src/security_catalog.rs:400 parse_catalog_bytes ~92 lines
src/store.rs:468 open ~116 lines
src/store.rs:1298 recall_memory ~102 lines
src/store.rs:2090 append_messages ~87 lines
src/tools/job.rs:238 execute ~123 lines
src/tools/local.rs:413 do_shell ~131 lines
src/tools/skill.rs:39 execute ~86 lines
src/tools/subagent.rs:88 execute ~118 lines
src/tui/app.rs:638 update_ui ~119 lines
src/tui/app.rs:817 update_key ~218 lines
src/tui/app.rs:1035 update_overlay_key ~125 lines
src/tui/app.rs:1181 submit ~126 lines
src/tui/render.rs:141 wrap_styled ~81 lines
src/tui/render.rs:227 markdown_lines ~152 lines
src/tui/render.rs:1162 render_approval ~103 lines
src/tui/render.rs:1267 render ~168 lines
src/update.rs:490 install_new_binary ~142 lines
src/update.rs:836 run_update ~110 lines

## unwrap/expect/panic!/todo!/unimplemented!/dbg! outside #[cfg(test)] and tests/
src/agent.rs: 2
  src/agent.rs:593: let track = trackers.get_mut(child_id).expect("tracker inserted");
  src/agent.rs:622: let track = trackers.get(child_id).expect("tracker inserted");
src/main.rs: 7
  src/main.rs:730: let mut guard = ui_app.lock().expect("app mutex poisoned");
  src/main.rs:767: let guard = ui_app.lock().expect("app mutex poisoned");
  src/main.rs:775: let mut guard = ui_app.lock().expect("app mutex poisoned");
  src/main.rs:825: let mut s = session_opt.take().expect("session idle");
  src/main.rs:846: let eff = queued.pop_front().expect("queued");
  src/main.rs:869: let mut s = session_opt.take().expect("session idle");
  src/main.rs:1788: .expect("tokio runtime");
src/provider/mod.rs: 9
  src/provider/mod.rs:727: let path = read_path.clone().unwrap();
  src/provider/mod.rs:771: let path = write_path.clone().unwrap();
  src/provider/mod.rs:781: let path = read_path.clone().unwrap();
  src/provider/mod.rs:808: serde_json::json!({"thread_id": own_id.clone().unwrap(), "report_to_parent": report}),
  src/provider/mod.rs:818: let (key, value) = parse_remember(&last_user).unwrap();
  src/provider/mod.rs:833: let name = parse_path_after(&last_user, "load skill").unwrap();
  src/provider/mod.rs:888: vec![root_clone.unwrap()]
  src/provider/mod.rs:923: let path = user[user.find("edit file ").unwrap() + "edit file ".len()..]
  src/provider/mod.rs:936: let path = user[user.find("write file ").unwrap() + "write file ".len()..]
src/tools/local.rs: 1
  src/tools/local.rs:494: let _ = tx.send(Err(last_err.expect("at least one shell candidate tried")));
src/tui/app.rs: 1
  src/tui/app.rs:62: *self.now.lock().expect("fake clock poisoned")
src/tui/approver.rs: 5
  src/tui/approver.rs:66: let mut g = self.inner.lock().expect("approval slot poisoned");
  src/tui/approver.rs:72: let mut g = self.inner.lock().expect("approval slot poisoned");
  src/tui/approver.rs:79: let mut g = self.inner.lock().expect("approval slot poisoned");
  src/tui/approver.rs:85: let mut g = self.inner.lock().expect("approval slot poisoned");
  src/tui/approver.rs:92: g = self.ready.wait(g).expect("approval slot poisoned");
TOTAL outside tests: 25

## unsafe occurrences (src/)
src/tools/job.rs:35:    unsafe {
src/tools/job.rs:54:        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
src/tools/local.rs:156:    let rc = unsafe { libc::kill(-pgid, 0) };
src/tools/local.rs:191:    let _ = unsafe { libc::kill(-pid, libc::SIGTERM) };
src/tools/local.rs:200:        let _ = unsafe { libc::kill(-pid, libc::SIGKILL) };
src/tools/local.rs:469:                unsafe {
src/tools/local.rs:823:        if unsafe { libc::kill(pid, 0) } == 0 {
src/tools/subagent.rs:31:unsafe impl Send for StopChildTool {}
src/tools/subagent.rs:32:unsafe impl Sync for StopChildTool {}
src/tools/subagent.rs:86:    // local thread via spawn_local (see the unsafe Send/Sync note above).
src/workflow.rs:231:                        "unsafe path component in artifact: {}",

## clippy: cargo clippy --all-targets -- -D warnings
PASS

## cargo deny / cargo audit
cargo deny: not installed — not measured
cargo audit: not installed — not measured

## coverage (cargo llvm-cov --summary-only)
not measured — cargo-llvm-cov not installed

## total test count
tests listed: 260

## After — T00 (branch `t00-quality-hardening`, `scripts/quality.sh` output)

Fuzz (T00 Q10): `cargo +nightly fuzz run` 301s each — skill_frontmatter
2,735,427 runs, workflow_manifest 3,210,684 runs, **no crashes**
(no artifacts). Gate evidence: `EMBER_CI_MODE=native ./scripts/ci.sh --full`
exit 0 (native PASS, cargo deny PASS, cargo audit PASS,
`cargo test --features security` PASS, TUI screenshot suite:
PASS — 20/24 identical, 4 expected diffs (listed), tmux 3.8a, 2026-12-11 —
the T00-era note here recorded that tmux was unavailable locally;
that gap was closed by T00d D1, see "T00 complete" at the top).
`p0_restart` looped 20/20 pass.
One `p1_subagents` failure was observed only while fuzz+builds saturated
the CPU concurrently; clean re-runs pass (documented flake-under-load).

## Largest files (src/, lines)
```
    1906 src/main.rs
    1694 src/security.rs
    1675 src/agent.rs
    1434 src/tui/render.rs
    1418 src/provider/mod.rs
    1349 src/tui/app.rs
    1283 src/security_service.rs
     952 src/update.rs
     765 src/approver.rs
     747 src/tools/local.rs
     734 src/workflow/mod.rs
     651 src/security_catalog.rs
     648 src/ingress.rs
     614 src/store/messages.rs
     593 src/store/tests.rs
```

Files > 800 lines:
      1906 src/main.rs
      1694 src/security.rs
      1675 src/agent.rs
      1434 src/tui/render.rs
      1418 src/provider/mod.rs
      1349 src/tui/app.rs
      1283 src/security_service.rs
       952 src/update.rs

## Functions > 80 lines (brace-depth scan, advisory)
src/agent.rs:509 supervisor_loop ~145 lines
src/agent.rs:776 start ~152 lines
src/agent.rs:1062 context_breakdown ~84 lines
src/agent.rs:1173 drive_turn ~141 lines
src/bin/ember-ingress.rs:93 main ~115 lines
src/bin/ember-security-service.rs:101 main ~86 lines
src/main.rs:118 parse_cli ~99 lines
src/main.rs:286 run_doctor ~103 lines
src/main.rs:472 refresh_tui_snapshots ~109 lines
src/main.rs:648 run_tui ~328 lines
src/main.rs:1065 run_repl ~195 lines
src/main.rs:1261 run_async ~105 lines
src/main.rs:1385 run_workflow_cli ~151 lines
src/main.rs:1544 run_security_cli ~247 lines
src/picker.rs:94 pick_terminal ~84 lines
src/provider/mod.rs:670 stream ~339 lines
src/provider/openrouter.rs:387 invoke_model ~147 lines
src/security.rs:789 validate_parsed_manifest ~157 lines
src/security_catalog.rs:283 validate_entry ~113 lines
src/security_catalog.rs:400 parse_catalog_bytes ~92 lines
src/store/memory.rs:40 recall_memory ~102 lines
src/store/messages.rs:92 append_messages ~87 lines
src/tools/job.rs:236 execute ~123 lines
src/tools/local.rs:443 do_shell ~112 lines
src/tools/skill.rs:39 execute ~86 lines
src/tools/subagent.rs:86 execute ~98 lines
src/tui/app.rs:641 update_ui ~119 lines
src/tui/app.rs:820 update_key ~218 lines
src/tui/app.rs:1038 update_overlay_key ~125 lines
src/tui/app.rs:1184 submit ~126 lines
src/tui/render.rs:141 wrap_styled ~81 lines
src/tui/render.rs:227 markdown_lines ~152 lines
src/tui/render.rs:1162 render_approval ~103 lines
src/tui/render.rs:1267 render ~168 lines
src/update.rs:490 install_new_binary ~142 lines
src/update.rs:839 run_update ~110 lines

## unwrap/expect/panic!/todo!/unimplemented!/dbg! outside #[cfg(test)] and tests/
TOTAL outside tests: 0

## unsafe occurrences (src/)
src/tools/subagent.rs:21:/// replaces the former `unsafe impl Send/Sync` on a tool struct
src/bin/ember-security-service.rs:30:    unsafe_op_in_unsafe_fn
src/bin/ember-ingress.rs:23:    unsafe_op_in_unsafe_fn
src/lib.rs:10:    unsafe_op_in_unsafe_fn
src/sys/mod.rs:2://! environment policy and unix process signalling. All `unsafe`
src/sys/process.rs:4://! `CommandExt::pre_exec` (here) that contains `unsafe`. Every
src/sys/process.rs:31:    let rc = unsafe { libc::kill(pid, 0) };
src/sys/process.rs:48:    let rc = unsafe { libc::kill(-pgid, 0) };
src/sys/process.rs:70:    let rc = unsafe { libc::kill(-pgid, sig) };
src/sys/process.rs:85:    unsafe {
src/workflow/manifest.rs:81:                        "unsafe path component in artifact: {}",
src/main.rs:20:    unsafe_op_in_unsafe_fn

## clippy: cargo clippy --all-targets -- -D warnings
PASS

## cargo deny / cargo audit
cargo deny: PASS
cargo audit: PASS

## coverage (cargo llvm-cov --summary-only)
backup.rs                         120                32    73.33%          20                 9    55.00%         102                23    77.45%           0                 0         -
bin/ember-ingress.rs              118               118     0.00%           7                 7     0.00%          95                95     0.00%           0                 0         -
config.rs                         408                34    91.67%          37                 2    94.59%         338                27    92.01%           0                 0         -
ingress.rs                        484                93    80.79%          59                21    64.41%         453                77    83.00%           0                 0         -
main.rs                          1356               834    38.50%          89                61    31.46%        1093               712    34.86%           0                 0         -
migrate.rs                        265                28    89.43%          34                 1    97.06%         251                 4    98.41%           0                 0         -
picker.rs                         137               137     0.00%           6                 6     0.00%         114               114     0.00%           0                 0         -
provider/mod.rs                   705                47    93.33%          93                11    88.17%         625                38    93.92%           0                 0         -
provider/openrouter.rs            319               122    61.76%          51                22    56.86%         282                95    66.31%           0                 0         -
skills.rs                         171                 4    97.66%          14                 0   100.00%         128                 1    99.22%           0                 0         -
store/errors.rs                     8                 0   100.00%           2                 0   100.00%           6                 0   100.00%           0                 0         -
store/jobs.rs                     192               101    47.40%          13                 6    53.85%         172                63    63.37%           0                 0         -
store/memory.rs                   155                63    59.35%          11                 3    72.73%         120                34    71.67%           0                 0         -
store/messages.rs                 137                42    69.34%          51                16    68.63%         117                25    78.63%           0                 0         -
store/mod.rs                       35                10    71.43%           6                 2    66.67%          27                 3    88.89%           0                 0         -
store/scopes.rs                   170                37    78.24%          13                 0   100.00%         138                 3    97.83%           0                 0         -
store/skills.rs                   144                39    72.92%          10                 0   100.00%         109                 2    98.17%           0                 0         -
store/threads.rs                  148                49    66.89%          16                 2    87.50%         130                25    80.77%           0                 0         -
store/usage.rs                    183                42    77.05%          14                 0   100.00%         162                 5    96.91%           0                 0         -
store/workflow.rs                 383               102    73.37%          21                 0   100.00%         316                 0   100.00%           0                 0         -
sys/env.rs                         83                 0   100.00%          12                 0   100.00%          63                 0   100.00%           0                 0         -
sys/process.rs                     84                11    86.90%           7                 1    85.71%          67                10    85.07%           0                 0         -
tools/job.rs                      182               158    13.19%          28                24    14.29%         161               146     9.32%           0                 0         -
tools/local.rs                    446                84    81.17%          46                10    78.26%         418                71    83.01%           0                 0         -
tools/memory.rs                    33                 1    96.97%           8                 1    87.50%          22                 1    95.45%           0                 0         -
tools/mod.rs                       51                 3    94.12%           5                 2    60.00%          71                 3    95.77%           0                 0         -
tools/skill.rs                     28                 3    89.29%           7                 1    85.71%          20                 1    95.00%           0                 0         -
tools/subagent.rs                  52                 5    90.38%          12                 4    66.67%          47                 5    89.36%           0                 0         -
tools/workflow.rs                 183               153    16.39%          28                25    10.71%         165               152     7.88%           0                 0         -
tui/app.rs                        793               283    64.31%          70                11    84.29%         732               253    65.44%           0                 0         -
tui/approver.rs                   100                41    59.00%          11                 4    63.64%         103                39    62.14%           0                 0         -
tui/events.rs                       5                 0   100.00%           1                 0   100.00%           8                 0   100.00%           0                 0         -
tui/plain_sink.rs                  48                 3    93.75%           6                 1    83.33%          36                 3    91.67%           0                 0         -
tui/render.rs                    1490               367    75.37%          55                 9    83.64%        1131               270    76.13%           0                 0         -
update.rs                         664               276    58.43%          79                39    50.63%         648               241    62.81%           0                 0         -
update_tests_more.rs              349                 0   100.00%           8                 0   100.00%         371                 0   100.00%           0                 0         -
workflow/manifest.rs              104                27    74.04%           8                 2    75.00%          94                21    77.66%           0                 0         -
workflow/mod.rs                   685               141    79.42%          40                 8    80.00%         576                51    91.15%           0                 0         -
-----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------
TOTAL                           12788              3860    69.82%        1148               347    69.77%       11032              2964    73.13%           0                 0         -

## total test count
tests listed: 206

## Deferred (not in T00 scope / later Q5/Q9/Q10 work)

* Q5 file splits remaining >800 lines: `src/main.rs` (1906, → `cli/`),
  `src/agent.rs` (1675), `src/tui/render.rs` (1434), `src/tui/app.rs`
  (1349), `src/provider/mod.rs` (1418), `src/update.rs` (952, section
  split), plus frozen-feature `src/security.rs` (1694) and
  `src/security_service.rs` (1283), and fn>80 helper extraction.
* Q9 typed-error conversion of `SqliteStoreError`/`WorkflowError`
  String wrappers to per-module `thiserror` enums.
* Q2 `clippy::needless_pass_by_value` deny (23 sites, mostly
  `serve()`/constructor signatures the Q5/Q8 rewrites touch).
* Coverage to 85% for `ingress` (fault-injection error branches) and
  `tools/local` (shell fallback candidates, search skip dirs);
  binary-crate coverage (main.rs/picker/bin) needs subprocess
  instrumentation (`LLVM_PROFILE_FILE` merge) to measure honestly.
* `read_request` hand parser removal (retained for frozen
  `security_service`; goes with unfreezing or deleting that mode).

## After — T00b B5 (`t00b-b1-q5-splits`; lint + coverage, measured this session)

Commits: lint enablement/fixes, then fault-injection coverage tests
(test counts 231 → 256 default features; 314 → 339 `--all-features`).

### `clippy::needless_pass_by_value` — enabled, 0 allowed exceptions

Enabled `deny` in `src/lib.rs`, `src/main.rs`,
`src/bin/ember-ingress.rs`, `src/bin/ember-security-service.rs`.
21 flagged argument sites fixed (15 under default features, +5 in
`security_service.rs` under `--features security`, +1 in
`tests/p6_catalog_skills.rs`); **0 sites kept with `#[allow]`**:

* Borrowed: `TurnStats::merge(&TurnStats)`,
  `prompt_on_tty_with_text(&str)`, `continuation_chunks(&str)`,
  `finalize_cli(&[String])`, `HttpResponse::json(&Value)`,
  `json_response(&Value)`, `put_line(&Line)` (32 callsites),
  `local_tools`/`worker_tools`/`all_tools` (`&Arc<…>`/`&Db`;
  `all_tools`' workspace/db also borrowed — they would have been
  flagged after the cascade), `serve_security(&TcpListener, &Arc<_>, …)`.
* Marked `Copy` (clippy's own suggestion; all fields are scalars or
  borrows, so nothing is cloned): `ExecuteParams`, `ApprovalBoxLayout`.

`cargo clippy --all-targets --locked -- -D warnings` and the
`--all-features` variant are both clean; `cargo fmt --check` clean.

### Coverage (cargo-llvm-cov 0.9.4, default features)

Before = at `d1dedcb` (start of B5), after = B5 tests, both measured
with `cargo llvm-cov --locked --summary-only`:

| File | Before (`d1dedcb`) | After (B5) |
|---|---|---|
| `ingress.rs` lines | 86.18% (709 lines) | **95.74%** (1034) |
| `tools/local.rs` lines | 86.39% (485 lines) | **95.50%** (489) |
| TOTAL lines (suite only) | 73.51% (12,317) | 75.10% (12,641) |

(Both targets were already ≥85% at `d1dedcb` thanks to the B2/B3
tests; the T00 figures were 83.0%/83.0%. B5 added fault-injection
tests — dropped-table/poisoned-lock store errors, tenant conflict,
telegram branches, env fail-closed parsing, missing-root and
read-only-file tools errors, shell-candidate fallback via the
extracted `spawn_shell_child` — to widen the margin.)

Binary crate, measured honestly by merging subprocess profiles.
Exact commands run:

```
cargo llvm-cov clean --workspace
LLVM_PROFILE_FILE="$PWD/target/llvm-cov-target/Ember-subprocess-%p-%m.profraw" \
  cargo llvm-cov --locked --no-report
# manual instrumented-binary runs (target/llvm-cov-target/debug/{ember,ember-ingress})
# with LLVM_PROFILE_FILE="$PWD/target/llvm-cov-target/Ember-manual-%p-%m.profraw",
# isolated temp data/workspace dirs and scrubbed API-key env:
#   ember --help | --version | --bogus (exit 2) | security (exit 2, uncompiled)
#   ember --doctor (EMBER_FAKE_MODEL=1, exit 0)
#   ember --fake --once hello (exit 0)
#   printf '/help\n/exit\n' | ember --fake (piped REPL, exit 0)
#   ember workflow (no args, usage exit 2)
#   ember-ingress (no token, exit 2) | --backup (missing operands, exit 2)
#   ember-ingress --healthcheck to 127.0.0.1:9 (exit 1)
#   ember-ingress --backup/--restore on a temp sqlite db (exit 0), --backup missing src (exit 1)
cargo llvm-cov report --summary-only
```

(The suite run itself also sets `LLVM_PROFILE_FILE` for the test
binaries, and subprocesses spawned by tests such as `p4_parity`,
`p0_restart`, `q9_redaction` inherit it — verified: `p4_parity`
alone yields main.rs coverage.) Merged result
(`cargo llvm-cov report`, 33 suite + 14 manual profraws):

| Binary-crate file | Lines |
|---|---|
| `main.rs` | 91.30% (46 lines, 4 missed) |
| `cli/args.rs` | 86.47% |
| `cli/doctor.rs` | 88.24% |
| `cli/workflow_cmd.rs` | 83.06% |
| `cli/once.rs` | 81.48% |
| `cli/mod.rs` | 75.86% |
| `cli/repl.rs` | 34.06% (piped `/help`+`/exit` run only) |
| `cli/models.rs` | 0.00% — needs a live provider |
| `cli/snapshots.rs` | 0.00% — TUI snapshot refresh (TTY host) |
| `cli/tui_host.rs` | 0.83% — interactive TTY host loop |
| **cli/ aggregate** | **39.88%** (1161 lines, 463 covered) |
| **main.rs + cli/** | **41.84%** (1207 lines) |
| `bin/ember-ingress.rs` | 37.89% (95 lines) |
| `picker.rs` (lib, TTY picker) | 0.00% |

Still unmeasured (honest zeros above, not estimates): TTY-only paths
(`cli/tui_host.rs`, `cli/snapshots.rs`, `picker.rs`, most of
`cli/repl.rs`), live-provider paths (`cli/models.rs`, the `update`
branch of `main.rs` which needs network), `ember-ingress` successful
serve/bind path (a signal-killed server would not flush its profile;
bad-config/backup/healthcheck-refused exits are measured), and
`main.rs` lines 42 (job-worker dispatch), 87–88 (tokio runtime
build failure).

### Files > 800 lines and functions > 80 lines (B5 measurement)

Raw `wc -l` >800: `security.rs` 1694, `ingress.rs` 1548,
`security_service.rs` 1283, `tools/local.rs` 921, `workflow/mod.rs`
888. Production lines (cut at first `#[cfg(test)]`): `security.rs`
1459, `security_service.rs` 1283, `workflow/mod.rs` 888 are the only
three >800; the first two are frozen-feature files, `workflow/mod.rs`
is a non-frozen residual (contra earlier assumptions; B1 splits did
not include it).

Post-B5 follow-up (`53bb6b3`, pure move): the `WorkflowError` enum,
`io_with`, and `From` impls moved verbatim to `workflow/errors.rs`
(137 lines), leaving `workflow/mod.rs` at 761 lines — so the only
production files >800 are now the two frozen-feature exceptions.

Functions >80 (`scripts/quality.sh` brace scan): 12 total.

* Frozen-feature: `security.rs:789 validate_parsed_manifest ~157`,
  `security_catalog.rs:283 validate_entry ~113`,
  `security_catalog.rs:400 parse_catalog_bytes ~92`,
  `bin/ember-security-service.rs:101 main ~84` — frozen behind the
  `security` feature; untouched by design.
* `bin/ember-ingress.rs:95 main ~115` — binary entrypoint: flag
  dispatch + env config + bind + serve wiring in one `main`.
* `ingress.rs:654 serve_with_limits ~140` — the accept loop itself
  (runtime, shutdown watcher, connection-cap semaphore, per-conn
  tasks); extracting helpers would scatter loop state.
* `picker.rs:94 pick_terminal ~84` — one interactive raw-mode TTY
  read loop with a non-TTY fallback.
* `store/memory.rs:39 recall_memory ~98` — one cohesive scoped SQL
  recall (scope resolution + newest-row selection).
* `store/messages.rs:87 append_messages ~85` — one transactional
  append with pending-usage queue consumption on commit.
* `tools/job.rs:237 execute ~96`, `tools/skill.rs:39 execute ~96`,
  `tools/subagent.rs:55 execute ~104` — upstream `Tool::execute`
  trait methods (worker gate → approval → effect → tool result are
  one call flow each).

### Deferred (current, superseding the T00 list above)

* Frozen `security.rs`/`security_service.rs` splits go with
  unfreezing/deleting the security feature. (The `workflow/mod.rs`
  888-line residual measured by B5 was closed post-B5 by the
  `workflow/errors.rs` pure-move split, `53bb6b3`.)
* Shell-tool `cwd` residual **closed** post-B5: `do_shell` confines
  via `Workspace::confine`, opens the cwd subdir through the root
  `Dir` handle, and the child `fchdir`s to that handle's fd in
  `pre_exec` (`sys::process::detach_at_dir`); deterministic swap
  test `shell_cwd_after_resolve_symlink_swap_cannot_escape`.
  Non-unix keeps the resolved display path (documented residual).
* `Box<dyn Error>` remains only at upstream-trait-forced sites:
  6 `Tool::execute` impls, `ModelProvider` impls, and
  `ThreadConfigSource::resolve` — typed errors convert to the
  boxed form once at those boundaries. The agent session/children
  APIs were converted to typed `SessionError` post-B5 (Display
  text preserved; the single `From<Box<dyn Error>>` flattening
  point is that enum's constructor).
* Binary/TTY coverage residuals listed under Coverage above
  (`cli/tui_host.rs`, `cli/snapshots.rs`, `cli/models.rs`,
  `picker.rs`, `ember-ingress` serve path) need a TTY/live-provider
  harness to measure.
* `read_request` hand parser retained for frozen `security_service`;
  goes with unfreezing or deleting that mode (unchanged from T00).

### Post-B5 follow-ups (residual closure)

Measured after the follow-up commits (suite-only `cargo llvm-cov
--locked --summary-only`, no subprocess merge this run; B5's merged
numbers above stand as the binary-crate measurement): ingress
93.61% lines, `tools/local.rs` 96.93%, `tools/workspace.rs` 91.30%
(all ≥85%). Load verification on the integrated tree:
`p1_subagents` 50/50 under full CPU load and `p0_restart` 20/20
(cloud run, slowest iterations 10.7s / 6.5s).

## Performance baseline

Run `./scripts/bench.sh` with a populated Cargo dependency cache. The
`measure` profile uses unoptimized code without debug symbols to bound
cold build time. Compare runs on the same machine and profile. These are
single fixed workloads, so repeat before interpreting small differences.

Each workload opens a fresh temporary WAL database. Setup and seeding are
excluded. Both event runs enqueue 10,000 rows and drain them in batches of
eight, completing each event. Percentiles measure the claim call only.
The chain uses the default dispatcher and measures enqueue to handler entry
for all 20 events, including the initial dispatch. The append row includes
100 separate assistant appends with usage on one thread.

The contention test measures 100 batches, first alone and then alongside
a reader issuing 100 tail queries of 5,000 records each on the shared Db.
Totals cover the writer, excluding any remaining reader time. Percentiles
use nearest rank. Use `./scripts/quality.sh --counters` for the matching
lexical estimates. Casts count primitive numeric and character targets
and inferred types. Restricted visibility methods are excluded.

Apple M1, macOS 26.5.1, 2026-12-16, production tree 25269ca. Clean build and run in 160.53 seconds.


    workload                             total_ms       p50_us       p99_us
    append_messages_100                     23.10            -            -
    dispatch_latency_chain                4927.01    253448.21    334610.00
    events_claim_with_100k_done           2592.31       312.17       549.71
    events_enqueue_claim_complete         2780.15       319.62       689.29
    claims_without_reads                   112.72       300.04       434.25
    status_read_during_claims              137.62       299.96       415.83
