//! P1 approval-binding proof through the public `ember::approver` API.
//!
//! Exit criterion under test: refusal to honor stale or forged approval.
//! `Approver::approve` is synchronous and per-call — there is no stored
//! grant or token to replay — so these tests prove, via the audit log,
//! that every call is freshly evaluated and bound to its exact
//! tool + summary, that mutated summaries are audited as mutated, and
//! that newline injection cannot forge extra audit lines.

use ember::approver::{
    args_hash, bound_args_hash, fixed_approver, parse_tty_answer, Approver, Decision,
    PolicyApprover,
};
use std::path::{Path, PathBuf};

fn policy(mode: &str, audit_path: PathBuf) -> PolicyApprover {
    PolicyApprover {
        mode: mode.to_string(),
        audit_path: Some(audit_path),
    }
}

fn audit_lines(path: &Path) -> Vec<String> {
    let content = std::fs::read_to_string(path).unwrap_or_default();
    content.lines().map(|l| l.to_string()).collect()
}

/// Prompting requires a controlling terminal openable for read+write;
/// probing opens but never reads, so it cannot block.
fn tty_available() -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .open("/dev/tty")
        .is_ok()
        && std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/tty")
            .is_ok()
}

#[test]
fn parse_tty_answer_allows_only_y_or_yes() {
    assert_eq!(parse_tty_answer("y"), Decision::Allow);
    assert_eq!(parse_tty_answer("YES\n"), Decision::Allow);
    assert_eq!(parse_tty_answer(""), Decision::Deny);
    assert_eq!(parse_tty_answer("yep"), Decision::Deny);
    assert_eq!(parse_tty_answer("yes please"), Decision::Deny);
}

#[test]
fn deny_mode_denies_every_tool_and_audits_exact_args() {
    let dir = tempfile::tempdir().expect("td");
    let path = dir.path().join("audit.log");
    let a = policy("deny", path.clone());
    let cases = [
        ("write", "write {\"path\":\"a.txt\",\"content\":\"hi\"}"),
        ("shell", "shell {\"command\":\"ls\"}"),
        (
            "run_delayed_job",
            "run_delayed_job {\"seconds\":2,\"label\":\"proof\"}",
        ),
    ];
    for (tool, summary) in cases {
        assert_eq!(a.approve(tool, summary), Decision::Deny, "{tool}");
    }
    let lines = audit_lines(&path);
    assert_eq!(lines.len(), cases.len(), "{lines:?}");
    for (line, (tool, summary)) in lines.iter().zip(cases.iter()) {
        assert!(
            line.contains(&format!(
                "tool={tool} decision=deny hash={} args={summary}",
                args_hash(tool, summary)
            )),
            "line: {line}"
        );
    }
}

#[test]
fn allow_mode_writes_allow_audit_line() {
    let dir = tempfile::tempdir().expect("td");
    let path = dir.path().join("audit.log");
    let a = policy("allow", path.clone());
    let summary = "edit {\"path\":\"a.txt\",\"old_string\":\"hi\",\"new_string\":\"bye\"}";
    assert_eq!(a.approve("edit", summary), Decision::Allow);
    let lines = audit_lines(&path);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains(&format!(
            "tool=edit decision=allow hash={} args={summary}",
            args_hash("edit", summary)
        )),
        "{}",
        lines[0]
    );
}

#[test]
fn deny_is_per_call_and_mutated_summary_is_audited_as_mutated() {
    // A deny decision for one summary is not a reusable grant: the next
    // call is evaluated fresh, and the mutated summary is what lands in
    // the audit log for that second call.
    let dir = tempfile::tempdir().expect("td");
    let path = dir.path().join("audit.log");
    let a = policy("deny", path.clone());
    let first = "write {\"path\":\"a.txt\",\"content\":\"safe\"}";
    let mutated = "write {\"path\":\"a.txt\",\"content\":\"tampered\"}";
    assert_eq!(a.approve("write", first), Decision::Deny);
    assert_eq!(a.approve("write", mutated), Decision::Deny);
    let lines = audit_lines(&path);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[0].contains(&format!(
            "decision=deny hash={} args={first}",
            args_hash("write", first)
        )),
        "{}",
        lines[0]
    );
    assert!(
        lines[1].contains(&format!(
            "decision=deny hash={} args={mutated}",
            args_hash("write", mutated)
        )),
        "{}",
        lines[1]
    );
    // Mutated args bind to a different hash: no approval transfers.
    assert_ne!(args_hash("write", first), args_hash("write", mutated));
}

#[test]
fn newline_injection_cannot_forge_audit_lines() {
    let dir = tempfile::tempdir().expect("td");
    let path = dir.path().join("audit.log");
    let a = policy("deny", path.clone());
    let forged = "write {\"content\":\"x\"}\n999 tool=shell decision=allow args=forged";
    assert_eq!(a.approve("write", forged), Decision::Deny);
    let lines = audit_lines(&path);
    assert_eq!(lines.len(), 1, "exactly one audit line, got: {lines:?}");
    assert!(
        lines[0].contains(&format!(
            "decision=deny hash={} args=write {{\"content\":\"x\"}} 999 tool=shell decision=allow args=forged",
            args_hash("write", forged)
        )),
        "{}",
        lines[0]
    );
}

#[test]
fn fixed_approver_instances_do_not_share_audit_state() {
    let dir = tempfile::tempdir().expect("td");
    let path_a = dir.path().join("a.log");
    let path_b = dir.path().join("b.log");
    let a = fixed_approver(Decision::Deny, Some(path_a.clone()));
    let b = fixed_approver(Decision::Allow, Some(path_b.clone()));
    assert_eq!(a.approve("write", "write {\"x\":1}"), Decision::Deny);
    assert_eq!(b.approve("write", "write {\"x\":1}"), Decision::Allow);
    assert_eq!(audit_lines(&path_a).len(), 1);
    assert_eq!(audit_lines(&path_b).len(), 1);
    assert!(audit_lines(&path_a)[0].contains("decision=deny"));
    assert!(audit_lines(&path_b)[0].contains("decision=allow"));
}

#[test]
fn bound_approval_audits_thread_and_call_with_bound_hash() {
    // P1 §5.3/T7: the audit line binds (tool, args_json, thread_id,
    // tool_call_id) — thread/call fields present, hash recomputes over
    // all four, and the same args under a different call bind differently.
    let dir = tempfile::tempdir().expect("td");
    let path = dir.path().join("audit.log");
    let a = policy("deny", path.clone());
    let summary = "write {\"path\":\"a.txt\",\"content\":\"hi\"}";
    assert_eq!(
        a.approve_bound("write", summary, "thread-1", "call-1"),
        Decision::Deny
    );
    assert_eq!(
        a.approve_bound("write", summary, "thread-1", "call-2"),
        Decision::Deny
    );
    let lines = audit_lines(&path);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(
        lines[0].contains(&format!(
            "tool=write thread=thread-1 call=call-1 decision=deny hash={} args={summary}",
            bound_args_hash("write", summary, "thread-1", "call-1")
        )),
        "{}",
        lines[0]
    );
    assert!(
        lines[1].contains(&format!(
            "call=call-2 decision=deny hash={}",
            bound_args_hash("write", summary, "thread-1", "call-2")
        )),
        "{}",
        lines[1]
    );
    assert_ne!(
        bound_args_hash("write", summary, "thread-1", "call-1"),
        bound_args_hash("write", summary, "thread-1", "call-2"),
        "a decision for call-1 must not bind call-2"
    );
    // Forged lines via thread/call values are squashed onto the real line.
    assert_eq!(
        a.approve_bound("write", summary, "t\n999 tool=shell decision=allow", "c"),
        Decision::Deny
    );
    let lines = audit_lines(&path);
    assert_eq!(lines.len(), 3, "one line per call, got: {lines:?}");
    assert!(
        lines.iter().all(|l| l.contains("decision=deny")),
        "{lines:?}"
    );
}

#[test]
fn ask_mode_without_tty_denies() {
    if tty_available() {
        eprintln!("skipping: a tty is available in this test environment");
        return;
    }
    let dir = tempfile::tempdir().expect("td");
    let path = dir.path().join("audit.log");
    let a = policy("ask", path.clone());
    assert_eq!(
        a.approve("shell", "shell {\"command\":\"ls\"}"),
        Decision::Deny
    );
    let lines = audit_lines(&path);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("tool=shell decision=deny"),
        "{}",
        lines[0]
    );
}
