use super::*;
use crate::approver::{Decision, FixedApprover};

fn tools(dir: &Path) -> LocalTools {
    LocalTools {
        workspace: Arc::new(Workspace::new(dir.to_path_buf())),
        approver: Arc::new(FixedApprover(Decision::Allow)),
        db: Db::open(&dir.join("ember-local-test.db")).expect("open test db"),
        child_max_tool_calls: 40,
    }
}

#[test]
fn worker_gate_root_mutating_none() {
    assert_eq!(worker_gate_error(false, true, 1, 40), None);
}

#[test]
fn worker_gate_root_read_none() {
    assert_eq!(worker_gate_error(false, false, 1, 40), None);
    // Root threads skip counting entirely, so even a huge count/cap 0 is fine.
    assert_eq!(worker_gate_error(false, false, 999, 0), None);
}

#[test]
fn worker_gate_worker_mutating_scope_error() {
    let err = worker_gate_error(true, true, 0, 40).expect("scope error");
    assert!(
        err.starts_with("Error: worker threads are read-only"),
        "{err}"
    );
}

#[test]
fn worker_gate_worker_read_under_cap_none() {
    assert_eq!(worker_gate_error(true, false, 1, 40), None);
    // Exactly at the cap is still allowed.
    assert_eq!(worker_gate_error(true, false, 40, 40), None);
}

#[test]
fn worker_gate_worker_read_over_cap_budget_error() {
    let err = worker_gate_error(true, false, 41, 40).expect("budget error");
    assert!(
        err.starts_with("Error: worker tool-call budget exceeded"),
        "{err}"
    );
}

#[test]
fn worker_gate_worker_read_cap_zero_budget_error() {
    // Cap 0 means zero reads allowed: the first read errors.
    let err = worker_gate_error(true, false, 1, 0).expect("budget error");
    assert!(
        err.starts_with("Error: worker tool-call budget exceeded"),
        "{err}"
    );
}

#[test]
fn read_write_edit_search_roundtrip_and_escape_rejected() {
    let dir = tempfile::tempdir().expect("td");
    let t = tools(dir.path());
    let w =
        t.do_write(&serde_json::json!({"path":"a/b.txt","content":"hello ember\nsecond line\n"}));
    assert!(w.starts_with("Wrote"), "{w}");
    let r = t.do_read(&serde_json::json!({"path":"a/b.txt"}));
    assert!(r.contains("hello ember"), "{r}");
    let e = t
        .do_edit(&serde_json::json!({"path":"a/b.txt","old_string":"second","new_string":"third"}));
    assert!(e.starts_with("Edited"), "{e}");
    let s = t.do_search(&serde_json::json!({"query":"third"}));
    assert!(s.contains("b.txt:2"), "{s}");
    let escape = t.do_read(&serde_json::json!({"path":"../outside.txt"}));
    assert!(escape.starts_with("Error:"), "{escape}");
    let abs_escape = t.do_write(&serde_json::json!({"path":"/tmp/ember-escape.txt","content":"x"}));
    assert!(abs_escape.starts_with("Error:"), "{abs_escape}");
}

#[cfg(unix)]
fn pid_is_alive(pid: i32) -> bool {
    crate::sys::process::probe_pid(pid)
}

#[cfg(unix)]
fn read_pid_file(path: &Path) -> i32 {
    let content = std::fs::read_to_string(path).expect("pid file written");
    content
        .trim()
        .parse::<i32>()
        .expect("pid file parses as pid")
}

#[cfg(unix)]
fn assert_pid_dead(pid: i32, what: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if !pid_is_alive(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !pid_is_alive(pid),
        "{what} pid {pid} still alive (kill(pid,0) did not report ESRCH)"
    );
}

/// T00 Q10 branch coverage: error/edge paths of the sync tools.
#[test]
fn tool_edge_paths() {
    let dir = tempfile::tempdir().expect("td");
    let t = tools(dir.path());
    // Missing/invalid args per tool.
    assert!(t.do_read(&serde_json::json!({})).starts_with("Error:"));
    assert!(t
        .do_write(&serde_json::json!({"path": "x"}))
        .starts_with("Error:"));
    assert!(t
        .do_edit(&serde_json::json!({"path": "x", "old_string": "a"}))
        .starts_with("Error:"));
    assert!(t.do_shell(&serde_json::json!({})).starts_with("Error:"));
    // Read with max_lines truncation note.
    let long = (0..5)
        .map(|i| format!("line{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(t
        .do_write(&serde_json::json!({"path": "many.txt", "content": long}))
        .starts_with("Wrote"));
    let r = t.do_read(&serde_json::json!({"path": "many.txt", "max_lines": 2}));
    assert!(r.contains("more lines"), "{r}");
    // Edit must occur exactly once (0 and 2 occurrences both refuse).
    let e0 = t.do_edit(
        &serde_json::json!({"path": "many.txt", "old_string": "absent", "new_string": "x"}),
    );
    assert!(e0.contains("exactly once"), "{e0}");
    assert!(t
        .do_write(&serde_json::json!({"path": "dup.txt", "content": "aa aa"}))
        .starts_with("Wrote"));
    let e2 =
        t.do_edit(&serde_json::json!({"path": "dup.txt", "old_string": "aa", "new_string": "b"}));
    assert!(e2.contains("exactly once"), "{e2}");
    // Edit on a missing file errors by name.
    let em =
        t.do_edit(&serde_json::json!({"path": "nope.txt", "old_string": "a", "new_string": "b"}));
    assert!(em.starts_with("Error:"), "{em}");
    // List: missing path, existing file, empty dir, populated dir.
    assert!(t
        .do_list(&serde_json::json!({"path": "missing"}))
        .starts_with("Error:"));
    assert!(t
        .do_list(&serde_json::json!({"path": "many.txt"}))
        .contains("many.txt"));
    std::fs::create_dir_all(dir.path().join("empty")).expect("empty dir");
    assert_eq!(
        t.do_list(&serde_json::json!({"path": "empty"})),
        "(empty directory)"
    );
    let l = t.do_list(&serde_json::json!({}));
    assert!(l.contains("many.txt"), "{l}");
    // Search: no matches, .git skipped.
    assert!(t
        .do_search(&serde_json::json!({"query": "zzz-no-hit"}))
        .starts_with("No matches"));
    std::fs::create_dir_all(dir.path().join(".git")).expect("git dir");
    std::fs::write(dir.path().join(".git/hidden.txt"), "needle-in-git").expect("git file");
    let s = t.do_search(&serde_json::json!({"query": "needle-in-git"}));
    assert!(s.starts_with("No matches"), ".git must be skipped: {s}");
    // Shell: cwd escape refused before spawn.
    let c = t.do_shell(&serde_json::json!({"command": "echo hi", "cwd": "../outside"}));
    assert!(c.starts_with("Error:"), "{c}");
}

#[test]
fn shell_normal_command_returns_exit_code_0() {
    let dir = tempfile::tempdir().expect("td");
    let t = tools(dir.path());
    let out = t.do_shell(&serde_json::json!({"command": "echo hello-ember"}));
    assert!(out.starts_with("exit_code=0"), "{out}");
    assert!(out.contains("hello-ember"), "{out}");
}

/// T00 Q6: a non-allowlisted variable (even one a denylist would
/// have missed, like `EMBER_Q6_TEST_SECRET`) is invisible to the
/// shell child; an `EMBER_SHELL_ENV_ALLOW`-listed one is not.
#[test]
fn shell_env_allowlist_hides_unlisted_and_passes_listed() {
    let dir = tempfile::tempdir().expect("td");
    let t = tools(dir.path());
    // Test-env mutation: names are unique to this test.
    std::env::set_var("EMBER_Q6_TEST_SECRET", "must-not-leak");
    std::env::set_var("EMBER_Q6_TEST_ALLOWED", "visible-value");
    std::env::remove_var("EMBER_SHELL_ENV_ALLOW");
    let out = t.do_shell(&serde_json::json!({"command":
        "echo \"secret=${EMBER_Q6_TEST_SECRET:-unset} allowed=${EMBER_Q6_TEST_ALLOWED:-unset} pathset=${PATH:+yes}\""}));
    assert!(out.contains("secret=unset"), "{out}");
    assert!(out.contains("allowed=unset"), "{out}");
    assert!(out.contains("pathset=yes"), "{out}");
    assert!(!out.contains("must-not-leak"), "{out}");

    std::env::set_var("EMBER_SHELL_ENV_ALLOW", "EMBER_Q6_TEST_ALLOWED");
    let out = t.do_shell(&serde_json::json!({"command":
        "echo \"secret=${EMBER_Q6_TEST_SECRET:-unset} allowed=${EMBER_Q6_TEST_ALLOWED:-unset}\""}));
    assert!(out.contains("secret=unset"), "{out}");
    assert!(out.contains("allowed=visible-value"), "{out}");

    std::env::remove_var("EMBER_Q6_TEST_SECRET");
    std::env::remove_var("EMBER_Q6_TEST_ALLOWED");
    std::env::remove_var("EMBER_SHELL_ENV_ALLOW");
}

#[cfg(unix)]
#[test]
fn shell_timeout_kills_leader() {
    let dir = tempfile::tempdir().expect("td");
    let t = tools(dir.path());
    let start = std::time::Instant::now();
    let out = t.do_shell(
        &serde_json::json!({"command": "echo $$ > pid.txt; sleep 30", "timeout_secs": 1}),
    );
    let elapsed = start.elapsed();
    assert!(out.contains("timed out"), "{out}");
    assert!(out.contains("process group was terminated"), "{out}");
    assert!(!out.contains("may still be running"), "{out}");
    assert!(elapsed < Duration::from_secs(15), "took {elapsed:?}: {out}");
    let pid = read_pid_file(&dir.path().join("pid.txt"));
    assert_pid_dead(pid, "leader");
}

#[cfg(unix)]
#[test]
fn shell_timeout_kills_grandchild() {
    let dir = tempfile::tempdir().expect("td");
    let t = tools(dir.path());
    let start = std::time::Instant::now();
    let out = t.do_shell(
        &serde_json::json!({"command": "sleep 30 & echo $! > grandchild_pid.txt; echo $$ > pid.txt; wait", "timeout_secs": 1}),
    );
    let elapsed = start.elapsed();
    assert!(out.contains("timed out"), "{out}");
    assert!(out.contains("process group was terminated"), "{out}");
    assert!(!out.contains("may still be running"), "{out}");
    assert!(elapsed < Duration::from_secs(15), "took {elapsed:?}: {out}");
    let leader = read_pid_file(&dir.path().join("pid.txt"));
    let grandchild = read_pid_file(&dir.path().join("grandchild_pid.txt"));
    assert_ne!(leader, grandchild);
    assert_pid_dead(leader, "leader");
    assert_pid_dead(grandchild, "grandchild");
}
