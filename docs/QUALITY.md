# Quality scorecard (T00)

Maintained by `scripts/quality.sh`. The **before** column is the baseline
at `ff571e3` (branch point for T00); each Q-item PR/batch appends an
**after** snapshot below and updates the summary table. Metrics are
measured, not estimated: coverage / cargo-deny / cargo-audit say
"not measured" when the tool is not installed.

## Summary

| Metric | Before (ff571e3) | After (T00 in progress) |
|---|---|---|
| Files > 800 lines (src/) | 12 | pending Q5 |
| Functions > 80 lines (brace scan, advisory) | see before block | pending Q5 |
| unwrap/expect/panic! outside tests | 25 | pending Q9/Q2 |
| unsafe sites | see before block (9 real + 2 string/comment mentions) | pending Q7 |
| cargo clippy -D warnings | PASS | pending |
| cargo deny / audit | not measured (not installed) | pending |
| coverage | not measured (cargo-llvm-cov not installed) | pending Q10 |
| Tests listed | 260 | pending |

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

## After — T00 final

_Pending: append the final `scripts/quality.sh` output here when all
Q-items land, and update the summary table above._
