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
fn tools_with_after_resolve_hook<F>(dir: &Path, hook: F) -> LocalTools
where
    F: Fn() + Send + Sync + 'static,
{
    let mut ws = Workspace::new(dir.to_path_buf());
    ws.set_after_resolve_hook_for_test(Arc::new(hook));
    LocalTools {
        workspace: Arc::new(ws),
        approver: Arc::new(FixedApprover(Decision::Allow)),
        db: Db::open(&dir.join("ember-local-test.db")).expect("open test db"),
        child_max_tool_calls: 40,
    }
}

/// T00b B3: a directory swapped for an escaping symlink between
/// `resolve_inside` and the open must not let a write land outside the
/// workspace. The swap is forced deterministically by the test hook
/// fired in `Workspace::confine` — exactly in the resolve/open window —
/// and the subsequent open goes through the root `Dir` handle, which
/// revalidates confinement and refuses the escaping symlink.
#[cfg(unix)]
#[test]
fn write_after_resolve_symlink_swap_cannot_escape() {
    let base = tempfile::tempdir().expect("td");
    let ws_root = base.path().join("ws");
    let sub = ws_root.join("sub");
    let outside = base.path().join("outside");
    std::fs::create_dir_all(&sub).expect("real subdir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    std::fs::write(outside.join("secret.txt"), "outside-sentinel").expect("outside file");

    let outside_hook = outside.clone();
    let t = tools_with_after_resolve_hook(&ws_root, move || {
        let _ = std::fs::remove_dir_all(&sub);
        let _ = std::os::unix::fs::symlink(&outside_hook, &sub);
    });

    // `sub` is a real in-workspace directory when the path resolves;
    // the hook replaces it with a symlink to `outside` before any I/O.
    let out = t.do_write(&serde_json::json!({"path": "sub/pwned.txt", "content": "pwned"}));
    assert!(out.starts_with("Error:"), "swapped write must fail: {out}");
    assert!(
        !outside.join("pwned.txt").exists(),
        "nothing may be written outside the workspace"
    );
    assert_eq!(
        std::fs::read_to_string(outside.join("secret.txt")).expect("outside file intact"),
        "outside-sentinel"
    );
}

/// T00b B3: same forced swap on the read side — the outside content
/// must neither be returned nor leaked into the error text.
#[cfg(unix)]
#[test]
fn read_after_resolve_symlink_swap_cannot_escape() {
    let base = tempfile::tempdir().expect("td");
    let ws_root = base.path().join("ws");
    let sub = ws_root.join("sub");
    let outside = base.path().join("outside");
    std::fs::create_dir_all(&sub).expect("real subdir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    std::fs::write(outside.join("secret.txt"), "OUTSIDE-SENTINEL").expect("outside file");

    let t = tools_with_after_resolve_hook(&ws_root, move || {
        let _ = std::fs::remove_dir_all(&sub);
        let _ = std::os::unix::fs::symlink(&outside, &sub);
    });

    let out = t.do_read(&serde_json::json!({"path": "sub/secret.txt"}));
    assert!(out.starts_with("Error:"), "swapped read must fail: {out}");
    assert!(
        !out.contains("OUTSIDE-SENTINEL"),
        "outside content must not leak: {out}"
    );
}

/// T00b follow-up: same forced swap on the shell `cwd` — the subdir
/// is opened through the root Dir handle after `confine`, so an
/// escaping symlink swapped in the window is refused and the shell
/// never spawns outside the workspace.
#[cfg(unix)]
#[test]
fn shell_cwd_after_resolve_symlink_swap_cannot_escape() {
    let base = tempfile::tempdir().expect("td");
    let ws_root = base.path().join("ws");
    let sub = ws_root.join("sub");
    let outside = base.path().join("outside");
    std::fs::create_dir_all(&sub).expect("real subdir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    std::fs::write(outside.join("secret.txt"), "OUTSIDE-SENTINEL").expect("outside file");

    let outside_hook = outside.clone();
    let t = tools_with_after_resolve_hook(&ws_root, move || {
        let _ = std::fs::remove_dir_all(&sub);
        let _ = std::os::unix::fs::symlink(&outside_hook, &sub);
    });

    let out = t.do_shell(&serde_json::json!({
        "command": "touch pwned.txt; cat secret.txt",
        "cwd": "sub",
    }));
    assert!(
        out.starts_with("Error:"),
        "swapped shell cwd must fail: {out}"
    );
    assert!(
        !outside.join("pwned.txt").exists(),
        "shell must not run outside the workspace"
    );
    assert!(
        !out.contains("OUTSIDE-SENTINEL"),
        "outside content must not leak: {out}"
    );
}

/// T00b B3: legitimate in-workspace symlinks keep working through the
/// `Dir`-handle I/O path (behaviour identical to the pre-B3 tools),
/// while escaping symlinks are rejected by every file tool and nested
/// escaping links are not descended into by list/search.
#[cfg(unix)]
#[test]
fn tools_follow_in_workspace_symlinks_and_reject_escaping_ones() {
    let base = tempfile::tempdir().expect("td");
    let ws_root = base.path().join("ws");
    let outside = base.path().join("outside");
    let real = ws_root.join("real");
    std::fs::create_dir_all(&real).expect("real dir");
    std::fs::create_dir_all(&outside).expect("outside dir");
    std::fs::write(real.join("f.txt"), "inside-content\nsecond\n").expect("inside file");
    std::fs::write(outside.join("secret.txt"), "OUTSIDE-SENTINEL").expect("outside file");
    std::os::unix::fs::symlink(&real, ws_root.join("inlink")).expect("in-workspace dir link");
    std::os::unix::fs::symlink(real.join("f.txt"), ws_root.join("flink"))
        .expect("in-workspace file link");
    std::os::unix::fs::symlink(&outside, ws_root.join("link")).expect("escaping dir link");
    std::os::unix::fs::symlink(outside.join("secret.txt"), ws_root.join("escfile"))
        .expect("escaping file link");
    let t = tools(&ws_root);

    // Reads/writes/edits through in-workspace symlinks behave as before.
    let r = t.do_read(&serde_json::json!({"path": "flink"}));
    assert!(r.contains("inside-content"), "read via file link: {r}");
    let r = t.do_read(&serde_json::json!({"path": "inlink/f.txt"}));
    assert!(r.contains("inside-content"), "read via dir link: {r}");
    let w = t.do_write(&serde_json::json!({"path": "inlink/new.txt", "content": "fresh"}));
    assert!(w.starts_with("Wrote"), "write via dir link: {w}");
    assert_eq!(
        std::fs::read_to_string(real.join("new.txt")).expect("written via link"),
        "fresh"
    );
    let e = t.do_edit(
        &serde_json::json!({"path": "flink", "old_string": "second", "new_string": "third"}),
    );
    assert!(e.starts_with("Edited"), "edit via file link: {e}");
    assert!(std::fs::read_to_string(real.join("f.txt"))
        .expect("edited via link")
        .contains("third"));

    // List/search descend into in-workspace links, never into escaping ones.
    let l = t.do_list(&serde_json::json!({"path": "inlink"}));
    assert!(l.contains("f.txt"), "list via dir link: {l}");
    let l = t.do_list(&serde_json::json!({}));
    assert!(l.contains("inlink"), "root listing names the link: {l}");
    assert!(
        !l.contains("secret.txt"),
        "root listing must not descend into escaping link: {l}"
    );
    let s = t.do_search(&serde_json::json!({"query": "inside-content"}));
    assert!(s.contains("f.txt"), "search finds inside content: {s}");
    let s = t.do_search(&serde_json::json!({"query": "OUTSIDE-SENTINEL"}));
    assert!(
        s.starts_with("No matches"),
        "search must not read outside the workspace: {s}"
    );

    // Escaping symlinks are refused by every file tool.
    let w = t.do_write(&serde_json::json!({"path": "link/evil.txt", "content": "pwned"}));
    assert!(w.starts_with("Error:"), "escaping write refused: {w}");
    let r = t.do_read(&serde_json::json!({"path": "escfile"}));
    assert!(r.starts_with("Error:"), "escaping read refused: {r}");
    assert!(!r.contains("OUTSIDE-SENTINEL"), "{r}");
    let r = t.do_read(&serde_json::json!({"path": "link/secret.txt"}));
    assert!(r.starts_with("Error:"), "escaping dir read refused: {r}");
    let e = t.do_edit(
        &serde_json::json!({"path": "link/secret.txt", "old_string": "OUTSIDE", "new_string": "x"}),
    );
    assert!(e.starts_with("Error:"), "escaping edit refused: {e}");
    let l = t.do_list(&serde_json::json!({"path": "link"}));
    assert!(l.starts_with("Error:"), "escaping list refused: {l}");
    let s = t.do_search(&serde_json::json!({"query": "OUTSIDE-SENTINEL", "path": "link"}));
    assert!(s.starts_with("Error:"), "escaping search refused: {s}");

    // Nothing outside the workspace changed.
    assert!(!outside.join("evil.txt").exists(), "no outside write");
    assert_eq!(
        std::fs::read_to_string(outside.join("secret.txt")).expect("outside file intact"),
        "OUTSIDE-SENTINEL"
    );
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

impl LocalTools {
    fn approve_bound(
        &self,
        tool: &str,
        args: &serde_json::Value,
        thread_id: &str,
        tool_call_id: &str,
    ) -> bool {
        self.approve_bound_result(tool, args, thread_id, tool_call_id)
            .is_ok()
    }
}

/// B5: `approve_bound` binds and returns the approver's decision verbatim.
#[test]
fn approve_bound_allow_and_deny() {
    let dir = tempfile::tempdir().expect("td");
    let allow = tools(dir.path());
    assert!(allow.approve_bound(
        "write",
        &serde_json::json!({"path": "x.txt", "content": "y"}),
        "thread-1",
        "call-1",
    ));
    let mut deny = tools(dir.path());
    deny.approver = Arc::new(FixedApprover(Decision::Deny));
    assert!(!deny.approve_bound(
        "write",
        &serde_json::json!({"path": "x.txt", "content": "y"}),
        "thread-1",
        "call-1",
    ));
}

/// B5 fault injection: a workspace root that does not exist (never
/// created, so no pinned `Dir` handle) makes every file tool fail at
/// `root_dir()` with its tool-specific "cannot …" prefix, and creates
/// nothing on disk.
#[test]
fn missing_workspace_root_errors_each_tool_by_name() {
    let dir = tempfile::tempdir().expect("td");
    // Canonical prefix: macOS tempdirs sit behind a `/var` symlink, and
    // `resolve_inside` canonicalizes existing components, so a missing
    // root under a non-canonical prefix would (correctly) read as an
    // escape rather than reaching `root_dir()`.
    let missing = std::fs::canonicalize(dir.path())
        .expect("canonical tempdir")
        .join("missing-root");
    let t = LocalTools {
        workspace: Arc::new(Workspace::new(missing.clone())),
        approver: Arc::new(FixedApprover(Decision::Allow)),
        db: Db::open(&dir.path().join("t.db")).expect("open test db"),
        child_max_tool_calls: 40,
    };
    let root_err = t.workspace.root_dir().expect_err("missing root must fail");
    assert!(
        root_err.to_string().contains("cannot open workspace root"),
        "{root_err}"
    );

    let r = t.do_read(&serde_json::json!({"path": "x.txt"}));
    assert!(r.starts_with("Error: cannot read "), "{r}");
    assert!(r.contains("cannot open workspace root"), "{r}");

    let l = t.do_list(&serde_json::json!({}));
    assert!(l.starts_with("Error: cannot open workspace root"), "{l}");

    let s = t.do_search(&serde_json::json!({"query": "needle"}));
    assert!(s.starts_with("Error: cannot open workspace root"), "{s}");

    let w = t.do_write(&serde_json::json!({"path": "x.txt", "content": "y"}));
    assert!(w.starts_with("Error: cannot write "), "{w}");
    assert!(w.contains("cannot open workspace root"), "{w}");

    let e = t.do_edit(&serde_json::json!({"path": "x.txt", "old_string": "y", "new_string": "z"}));
    assert!(e.starts_with("Error: cannot read "), "{e}");
    assert!(e.contains("cannot open workspace root"), "{e}");

    assert!(!missing.exists(), "no tool may create the missing root");
}

/// B5: mutating the public `root` field after construction must not
/// silently keep serving the originally pinned directory: `root_dir`
/// detects the mismatch and reopens the new root.
#[test]
fn workspace_root_dir_reopens_when_root_field_mutated() {
    let base = tempfile::tempdir().expect("td");
    let real1 = base.path().join("real1");
    let real2 = base.path().join("real2");
    std::fs::create_dir_all(&real1).expect("real1");
    std::fs::create_dir_all(&real2).expect("real2");
    std::fs::write(real1.join("f.txt"), "in-real1").expect("real1 file");
    std::fs::write(real2.join("f.txt"), "in-real2").expect("real2 file");

    let mut ws = Workspace::new(real1);
    ws.root = real2;
    let dir = ws.root_dir().expect("mutated root reopens");
    assert_eq!(
        dir.read_to_string("f.txt").expect("read via reopened root"),
        "in-real2"
    );
    assert_eq!(
        ws.confined_relative_path("f.txt").expect("confined"),
        PathBuf::from("f.txt")
    );
}

/// B5: a symlink loop inside the workspace is refused with the
/// too-many-symlinks error instead of looping forever.
#[cfg(unix)]
#[test]
fn symlink_loop_reports_too_many_symlinks() {
    let base = tempfile::tempdir().expect("td");
    let ws_root = base.path().join("ws");
    std::fs::create_dir_all(&ws_root).expect("ws");
    std::os::unix::fs::symlink("loop2", ws_root.join("loop1")).expect("loop1 link");
    std::os::unix::fs::symlink("loop1", ws_root.join("loop2")).expect("loop2 link");
    let t = tools(&ws_root);

    let e = t
        .workspace
        .resolve_inside("loop1/x.txt")
        .expect_err("symlink loop must be refused");
    assert_eq!(
        e.to_string(),
        "path 'loop1/x.txt' has too many symlinks (possible loop)"
    );
    let r = t.do_read(&serde_json::json!({"path": "loop1/x.txt"}));
    assert!(
        r.starts_with("Error: path 'loop1/x.txt' has too many symlinks"),
        "{r}"
    );
}

/// B5: `truncate`'s long branch — a read larger than the 60k display
/// cap ends with the exact truncated-char count.
#[test]
fn read_truncates_long_single_line_with_char_count() {
    let dir = tempfile::tempdir().expect("td");
    std::fs::write(dir.path().join("long.txt"), "a".repeat(70_000)).expect("long file");
    let t = tools(dir.path());
    let r = t.do_read(&serde_json::json!({"path": "long.txt"}));
    assert!(r.starts_with("1|aaa"), "line-numbered head kept");
    assert!(r.contains("…[truncated 10002 chars]"), "tail: {r:.80}…");
    assert!(
        r.chars().count() <= 60_030,
        "capped output, got {} chars",
        r.chars().count()
    );
}

/// B5: search argument validation, the >1MB file skip, and the
/// skip-directory set (`.git` covered in `tool_edge_paths`; here
/// `target`/`node_modules`).
#[test]
fn search_requires_query_and_skips_large_files_and_skip_dirs() {
    let dir = tempfile::tempdir().expect("td");
    let t = tools(dir.path());
    assert_eq!(
        t.do_search(&serde_json::json!({})),
        "Error: search requires string arg 'query'"
    );

    // >1MB file whose first token matches: skipped by size, not searched.
    std::fs::write(
        dir.path().join("big.txt"),
        format!("needle{}", "x".repeat(1_000_005)),
    )
    .expect("big file");
    std::fs::create_dir_all(dir.path().join("target")).expect("target dir");
    std::fs::write(dir.path().join("target/t.txt"), "needle-target").expect("target file");
    std::fs::create_dir_all(dir.path().join("node_modules")).expect("nm dir");
    std::fs::write(dir.path().join("node_modules/n.txt"), "needle-modules").expect("nm file");
    std::fs::write(dir.path().join("keep.txt"), "needle-keep\n").expect("keep file");

    let s = t.do_search(&serde_json::json!({"query": "needle"}));
    assert!(s.contains("keep.txt:1:"), "kept file searched: {s}");
    assert!(!s.contains("big.txt"), "oversized file skipped: {s}");
    assert!(!s.contains("needle-target"), "target/ skipped: {s}");
    assert!(!s.contains("needle-modules"), "node_modules/ skipped: {s}");
}

/// B5: the search hit cap stops collection at exactly 201 hits
/// (collect-then-break semantics) even with more matching files queued.
#[test]
fn search_hit_cap_stops_at_201_hits() {
    let dir = tempfile::tempdir().expect("td");
    for name in ["a.txt", "b.txt", "c.txt"] {
        let content = (0..150)
            .map(|i| format!("needle-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(dir.path().join(name), content).expect("match file");
    }
    let t = tools(dir.path());
    let s = t.do_search(&serde_json::json!({"query": "needle"}));
    assert_eq!(
        s.lines().count(),
        201,
        "hit-cap output: {:?}",
        &s[..s.len().min(200)]
    );
    assert!(s.lines().all(|l| l.contains("needle")), "{s:.200}");
}

/// B5: write failures are named distinctly — parent-is-a-file fails
/// at parent creation, target-is-a-directory fails at the write —
/// and neither mutates what was already on disk.
#[test]
fn write_parent_is_file_and_target_is_dir_error_by_name() {
    let dir = tempfile::tempdir().expect("td");
    std::fs::write(dir.path().join("blocker"), "blocker-content").expect("blocker file");
    std::fs::create_dir_all(dir.path().join("adir")).expect("adir");
    let t = tools(dir.path());

    let w = t.do_write(&serde_json::json!({"path": "blocker/inner.txt", "content": "x"}));
    assert!(w.contains("Error: cannot create parent dir:"), "{w}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("blocker")).expect("blocker intact"),
        "blocker-content"
    );

    let w = t.do_write(&serde_json::json!({"path": "adir", "content": "x"}));
    assert!(w.starts_with("Error: cannot write "), "{w}");
    assert!(w.contains("adir"), "{w}");
    assert!(dir.path().join("adir").is_dir(), "adir untouched");
}

/// B5: editing a read-only file reads fine, then fails at the write
/// with the file's content unchanged.
#[cfg(unix)]
#[test]
fn edit_on_readonly_file_fails_cannot_write_and_preserves_content() {
    // Root ignores mode bits, so there is no failure to assert.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("td");
    let target = dir.path().join("ro.txt");
    std::fs::write(&target, "hello world").expect("ro file");
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o444))
        .expect("make readonly");
    let t = tools(dir.path());
    let e = t.do_edit(
        &serde_json::json!({"path": "ro.txt", "old_string": "hello", "new_string": "bye"}),
    );
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644))
        .expect("restore writable");
    assert!(e.starts_with("Error: cannot write "), "{e}");
    assert!(e.contains("ro.txt"), "{e}");
    assert_eq!(
        std::fs::read_to_string(&target).expect("ro file intact"),
        "hello world"
    );
}

/// B5: `max_depth=0` lists names without descending, and an
/// unreadable subdirectory is still listed by name (its `read_dir`
/// failure ends that branch of the walk, not the whole listing).
#[cfg(unix)]
#[test]
fn list_depth_zero_stops_and_unreadable_subdir_listed_by_name_only() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("td");
    std::fs::create_dir_all(dir.path().join("sub")).expect("sub");
    std::fs::write(dir.path().join("sub/nested-deep.txt"), "deep").expect("nested file");
    std::fs::create_dir_all(dir.path().join("locked")).expect("locked");
    std::fs::write(dir.path().join("locked/locked-inner.txt"), "locked-content")
        .expect("locked file");
    let t = tools(dir.path());

    let l = t.do_list(&serde_json::json!({"path": ".", "max_depth": 0}));
    assert!(l.contains("sub/"), "depth-0 listing: {l}");
    assert!(
        !l.contains("nested-deep.txt"),
        "depth-0 must not descend: {l}"
    );

    let locked = dir.path().join("locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("lock dir");
    let l = t.do_list(&serde_json::json!({}));
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("unlock dir");
    assert!(l.contains("locked/"), "unreadable dir named: {l}");
    if unsafe { libc::geteuid() } != 0 {
        assert!(
            !l.contains("locked-inner.txt"),
            "unreadable dir not descended into: {l}"
        );
    }
}

/// B5 fault injection for the shell-candidate loop: a missing first
/// candidate falls through to the next one.
#[cfg(unix)]
#[test]
fn shell_child_falls_back_when_first_candidate_missing() {
    let dir = tempfile::tempdir().expect("td");
    let cwd_dir =
        cap_std::fs::Dir::open_ambient_dir(dir.path(), cap_std::ambient_authority()).expect("td");
    let child = spawn_shell_child(
        &["/nonexistent-ember-shell/zsh", "/bin/sh"],
        "printf shell-fallback-ok",
        &cwd_dir,
        dir.path(),
    )
    .expect("second candidate spawns");
    let out = child.wait_with_output().expect("wait");
    assert!(out.status.success(), "status: {:?}", out.status);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "shell-fallback-ok"
    );
}

/// B5: when every candidate is missing the last `NotFound` surfaces.
#[cfg(unix)]
#[test]
fn shell_child_all_candidates_missing_reports_not_found() {
    let dir = tempfile::tempdir().expect("td");
    let cwd_dir =
        cap_std::fs::Dir::open_ambient_dir(dir.path(), cap_std::ambient_authority()).expect("td");
    let e = spawn_shell_child(
        &["/nonexistent-ember-shell/a", "/nonexistent-ember-shell/b"],
        "true",
        &cwd_dir,
        dir.path(),
    )
    .expect_err("no candidate exists");
    assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");
}

/// B5: an empty candidate list is the "no shell candidate available"
/// error, not a panic or a silent success.
#[test]
fn shell_child_empty_candidates_reports_no_candidate() {
    let dir = tempfile::tempdir().expect("td");
    let cwd_dir =
        cap_std::fs::Dir::open_ambient_dir(dir.path(), cap_std::ambient_authority()).expect("td");
    let e = spawn_shell_child(&[], "true", &cwd_dir, dir.path()).expect_err("empty list must fail");
    assert!(
        e.to_string().contains("no shell candidate available"),
        "{e}"
    );
}

/// B5: a non-`NotFound` spawn error (candidate is a directory)
/// aborts immediately instead of falling through to a later,
/// working candidate.
#[cfg(unix)]
#[test]
fn shell_child_non_notfound_error_stops_without_fallback() {
    let dir = tempfile::tempdir().expect("td");
    let dir_as_prog = dir.path().to_str().expect("utf8 tempdir");
    let cwd_dir =
        cap_std::fs::Dir::open_ambient_dir(dir.path(), cap_std::ambient_authority()).expect("td");
    let e = spawn_shell_child(&[dir_as_prog, "/bin/sh"], "true", &cwd_dir, dir.path())
        .expect_err("directory candidate must not spawn");
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
}

/// B5: a shell killed by a signal has no exit code; the tool reports
/// the literal `signal` marker instead of a number.
#[test]
fn shell_self_kill_reports_signal_exit_code() {
    let dir = tempfile::tempdir().expect("td");
    let t = tools(dir.path());
    let out = t.do_shell(&serde_json::json!({"command": "kill -9 $$"}));
    assert!(out.starts_with("exit_code=signal\n--- stdout ---"), "{out}");
}

#[test]
fn large_read_counts_full_input_and_search_skips_it() {
    let dir = tempfile::tempdir().unwrap();
    let tools = tools(dir.path());
    let file = dir.path().join("large.txt");
    use std::io::Write as _;
    let mut file = std::fs::File::create(file).unwrap();
    file.write_all(b"needle").unwrap();
    let utf8_chunk = "é".repeat(4096);
    for _ in 0..2048 {
        file.write_all(utf8_chunk.as_bytes()).unwrap();
    }
    file.write_all(b"\r\nlast\n").unwrap();
    drop(file);
    let read = tools.do_read(&serde_json::json!({"path": "large.txt", "max_lines": 1}));
    assert!(read.starts_with("1|needleé"));
    assert!(
        read.ends_with("…[truncated 8328632 chars]"),
        "{:?}",
        read.chars().rev().take(40).collect::<Vec<_>>()
    );
    assert_eq!(
        tools.do_search(&serde_json::json!({"query": "needle", "path": "large.txt"})),
        "No matches for 'needle'"
    );
}

#[cfg(unix)]
#[test]
fn noisy_shell_drains_both_pipes_and_counts_truncation() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::new(dir.path().to_path_buf());
    let output = run_shell_command(
        "head -c 1048576 /dev/zero & head -c 1048576 /dev/zero >&2 & wait",
        workspace.root_dir().unwrap(),
        dir.path().to_path_buf(),
        10,
    );
    let expected = format!("{}…[truncated 1018576 chars]", "\0".repeat(30_000));
    assert_eq!(
        output,
        format!("exit_code=0\n--- stdout ---\n{expected}\n--- stderr ---\n{expected}")
    );
}
