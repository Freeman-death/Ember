# Quality scorecard (T00)

Maintained by `scripts/quality.sh`. The **before** column is the baseline
at `ff571e3` (branch point for T00); each Q-item PR/batch appends an
**after** snapshot below and updates the summary table. Metrics are
measured, not estimated: coverage / cargo-deny / cargo-audit say
"not measured" when the tool is not installed.

## Summary

| Metric | Before (ff571e3) | After (T00 in progress) |
|---|---|---|
| Files > 800 lines (src/) | 12 | 8 (main.rs, agent.rs, tui/render.rs, tui/app.rs, provider/mod.rs, update.rs + 2 frozen-feature files security.rs/security_service.rs) — Q5 splits done for store/, workflow/, tools/local, provider/openrouter, update tests; rest deferred (see Deferred) |
| Functions > 80 lines (brace scan, advisory) | see before block | 36 remain (see after block) — extraction into named helpers deferred with Q5 file splits |
| unwrap/expect/panic! outside tests | 25 | 0 |
| unsafe sites | see before block (9 real + 2 string/comment mentions) | only `src/sys/process.rs` (4 blocks, each `// SAFETY:` + tested) + 1 string literal |
| cargo clippy -D warnings | PASS | PASS (Q2 deny lints; selective pedantic deny redundant_clone/inefficient_to_string/semicolon_if_nothing_returned; `needless_pass_by_value` deferred) |
| cargo deny / audit | not measured (not installed) | PASS / PASS (exit 0 both; installed locally for this run) |
| coverage | not measured (cargo-llvm-cov not installed) | overall 73.1% lines (default features; binary/TTY files drag: main.rs 34.9%, picker/bin 0% — subprocess coverage not instrumented). Targets: store 87.7%, workflow 89.3%, approver 87.5%, migrate 98.4% ✓; ingress 83.0%, tools/local 83.0% (85% target missed by ~2pts: fault-injection branches / shell-candidate fallback — see Deferred) |
| Tests listed | 260 | 206 default features / 289 with `--features security` (p5/p6/p7 are feature-gated; available pool grew) |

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
`cargo test --features security` PASS, TUI screenshot suite SKIPPED —
tmux not installed locally). `p0_restart` looped 20/20 pass.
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
