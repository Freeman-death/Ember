//! Tool approval: read-only tools run automatically; mutating tools
//! (write/edit/shell/delayed job) go through an `Approver`. The default
//! terminal approver prompts on `/dev/tty` (so it works even when stdin is
//! piped) and fails closed if no terminal is available. Every decision is
//! appended to an audit log in the data dir. Approval is bound to the exact
//! tool name + arguments shown in the prompt; it is never stored as a
//! blanket grant: `Approver::approve` is evaluated synchronously on every
//! call, so a decision for one summary cannot be replayed for a different
//! (mutated) summary, and there is no token or cached grant to present
//! stale. Newlines in the tool/summary are squashed before auditing (and
//! before prompting) so a crafted summary cannot forge extra audit lines
//! or fake prompt lines.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;

mod outcome;
pub use outcome::ApprovalDenial;
use outcome::{approval_result, audit_decision};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny,
}

pub trait Approver: Send + Sync {
    fn approve(&self, tool: &str, summary: &str) -> Decision;

    /// Approval bound to the calling thread + tool call (P1 §5.3/T7):
    /// the audit line and the prompt hash cover
    /// `(tool, args_json, thread_id, tool_call_id)`, so a decision can
    /// never be replayed for a different call. Defaults to the legacy
    /// unbound `approve` for approvers that carry no audit/prompt.
    fn approve_bound(
        &self,
        tool: &str,
        summary: &str,
        _thread_id: &str,
        _tool_call_id: &str,
    ) -> Decision {
        self.approve(tool, summary)
    }

    /// Return the reason for a denial when the transport provides one.
    /// Older approvers retain their exact-call approval path and message.
    fn approve_bound_result(
        &self,
        tool: &str,
        summary: &str,
        thread_id: &str,
        tool_call_id: &str,
    ) -> Result<(), ApprovalDenial> {
        approval_result(self.approve_bound(tool, summary, thread_id, tool_call_id))
    }
}

/// Replace CR/LF with spaces so `s` stays on a single audit/prompt line.
pub(crate) fn squash(s: &str) -> String {
    s.chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect()
}

/// FNV-1a 64-bit hex over the exact (tool, summary) pair. Shown in the
/// prompt and recorded in the audit line so a decision is bound to the
/// full arguments. In ask mode, args too long to display in full are
/// denied outright (see `ask_outcome`), so the hash never stands in
/// for unseen text there; it still binds the audit record (and any
/// allow-mode execution) to the exact arguments.
pub fn args_hash(tool: &str, summary: &str) -> String {
    fnv1a_hex(&[tool, summary])
}

/// Bound hash (P1 T7): FNV-1a over `(tool, args_json, thread_id,
/// tool_call_id)` with NUL separators so field boundaries cannot be
/// shifted by crafted args. A decision recorded against this hash is
/// valid only for that exact thread + call.
pub fn bound_args_hash(tool: &str, summary: &str, thread_id: &str, tool_call_id: &str) -> String {
    fnv1a_hex(&[tool, summary, thread_id, tool_call_id])
}

fn fnv1a_hex(fields: &[&str]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |byte: u8| {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    };
    for (i, field) in fields.iter().enumerate() {
        if i > 0 {
            mix(0);
        }
        for byte in field.bytes() {
            mix(byte);
        }
    }
    format!("{hash:016x}")
}

/// Append one audit line: `ts tool=... decision=... hash=... args=...`.
/// Args are capped so a huge payload cannot bloat (or secret-stuff) the log.
pub(crate) fn write_audit(path: &Path, tool: &str, summary: &str, decision: Decision) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let squashed = squash(summary);
    let shown = if squashed.chars().count() > 2000 {
        format!(
            "{}…[audit truncated]",
            squashed.chars().take(2000).collect::<String>()
        )
    } else {
        squashed
    };
    let line = format!(
        "{} tool={} decision={} hash={} args={}\n",
        crate::store::now_unix(),
        squash(tool),
        if decision == Decision::Allow {
            "allow"
        } else {
            "deny"
        },
        args_hash(tool, summary),
        shown
    );
    append_audit_line(path, &line);
}

/// Bound audit line (P1 T7): `ts tool=... thread=... call=... decision=...
/// hash=... args=...` where hash covers (tool,args,thread,call).
pub(crate) fn write_audit_bound(
    path: &Path,
    tool: &str,
    summary: &str,
    thread_id: &str,
    tool_call_id: &str,
    decision: Decision,
) {
    let squashed = squash(summary);
    let shown = if squashed.chars().count() > 2000 {
        format!(
            "{}…[audit truncated]",
            squashed.chars().take(2000).collect::<String>()
        )
    } else {
        squashed
    };
    let line = format!(
        "{} tool={} thread={} call={} decision={} hash={} args={}\n",
        crate::store::now_unix(),
        squash(tool),
        squash(thread_id),
        squash(tool_call_id),
        if decision == Decision::Allow {
            "allow"
        } else {
            "deny"
        },
        bound_args_hash(tool, summary, thread_id, tool_call_id),
        shown
    );
    append_audit_line(path, &line);
}

fn append_audit_line(path: &Path, line: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Mode-driven approver: "allow" auto-approves, "deny" denies mutating
/// tools, anything else prompts on the terminal.
pub struct PolicyApprover {
    pub mode: String,
    pub audit_path: Option<std::path::PathBuf>,
}

impl PolicyApprover {
    pub fn is_auto_allow(&self) -> bool {
        self.mode == "allow"
    }
    pub fn is_auto_deny(&self) -> bool {
        self.mode == "deny"
    }
    fn audit(&self, tool: &str, summary: &str, decision: Decision) {
        if let Some(path) = &self.audit_path {
            write_audit(path, tool, summary, decision);
        }
    }
    fn audit_bound(
        &self,
        tool: &str,
        summary: &str,
        thread_id: &str,
        tool_call_id: &str,
        decision: Decision,
    ) {
        if let Some(path) = &self.audit_path {
            write_audit_bound(path, tool, summary, thread_id, tool_call_id, decision);
        }
    }
    fn decide(
        &self,
        summary: &str,
        prompt: impl FnOnce() -> Result<(), ApprovalDenial>,
    ) -> Result<(), ApprovalDenial> {
        if self.is_auto_allow() {
            Ok(())
        } else if self.is_auto_deny() {
            Err(ApprovalDenial::Policy)
        } else {
            ask_outcome(summary, prompt)
        }
    }
}

impl Approver for PolicyApprover {
    fn approve(&self, tool: &str, summary: &str) -> Decision {
        let decision = audit_decision(self.decide(summary, || {
            prompt_on_tty_with_text(&prompt_text(tool, summary))
        }));
        self.audit(tool, summary, decision);
        decision
    }

    fn approve_bound(
        &self,
        tool: &str,
        summary: &str,
        thread_id: &str,
        tool_call_id: &str,
    ) -> Decision {
        audit_decision(self.approve_bound_result(tool, summary, thread_id, tool_call_id))
    }

    fn approve_bound_result(
        &self,
        tool: &str,
        summary: &str,
        thread_id: &str,
        tool_call_id: &str,
    ) -> Result<(), ApprovalDenial> {
        let result = self.decide(summary, || {
            prompt_on_tty_with_text(&prompt_text_bound(tool, summary, thread_id, tool_call_id))
        });
        self.audit_bound(
            tool,
            summary,
            thread_id,
            tool_call_id,
            audit_decision(result),
        );
        result
    }
}

/// Test / one-shot approver with a fixed decision. Direct construction
/// performs no auditing (retained for existing callers such as tests in
/// `tools::local`); use `fixed_approver` / `PolicyApprover` when an audit
/// line is required.
pub struct FixedApprover(pub Decision);

impl Approver for FixedApprover {
    fn approve(&self, _tool: &str, _summary: &str) -> Decision {
        self.0
    }
}

/// Fixed-decision approver carrying its own audit path as instance state
/// (previously a process-global static, so the last `fixed_approver` call
/// silently redirected every instance's audit — a forged-audit vector).
pub struct AuditedFixedApprover {
    pub decision: Decision,
    pub audit_path: Option<std::path::PathBuf>,
}

impl Approver for AuditedFixedApprover {
    fn approve(&self, tool: &str, summary: &str) -> Decision {
        if let Some(path) = &self.audit_path {
            write_audit(path, tool, summary, self.decision);
        }
        self.decision
    }

    fn approve_bound(
        &self,
        tool: &str,
        summary: &str,
        thread_id: &str,
        tool_call_id: &str,
    ) -> Decision {
        if let Some(path) = &self.audit_path {
            write_audit_bound(path, tool, summary, thread_id, tool_call_id, self.decision);
        }
        self.decision
    }
}

pub fn fixed_approver(
    decision: Decision,
    audit_path: Option<std::path::PathBuf>,
) -> AuditedFixedApprover {
    AuditedFixedApprover {
        decision,
        audit_path,
    }
}

/// Parse one line of tty answer: only `y` / `yes` (case-insensitive,
/// surrounding whitespace ignored) allow; everything else denies.
pub fn parse_tty_answer(line: &str) -> Decision {
    match line.trim().to_lowercase().as_str() {
        "y" | "yes" => Decision::Allow,
        _ => Decision::Deny,
    }
}

/// Max squashed-argument characters shown in an ask-mode prompt
/// (P1 T7). Longer args are denied without prompting (see
/// `ask_outcome`), so truncated-display args never execute unseen.
pub const PROMPT_MAX_CHARS: usize = 500;

/// Ask-mode decision (P1 T7): if the squashed args exceed
/// `PROMPT_MAX_CHARS` they cannot be shown in full, so fail closed —
/// deny without prompting (the caller still audits the denial). The
/// allow/deny policy modes never reach here: allow mode is the
/// documented carve-out (owner policy, no display occurs), deny mode
/// denies everything anyway.
fn ask_outcome(
    summary: &str,
    prompt: impl FnOnce() -> Result<(), ApprovalDenial>,
) -> Result<(), ApprovalDenial> {
    if squash(summary).chars().count() > PROMPT_MAX_CHARS {
        Err(ApprovalDenial::Unreviewable)
    } else {
        prompt()
    }
}

/// Build the prompt text. The summary is squashed to one line (so args
/// cannot inject fake prompt lines) and truncated to 500 chars; when
/// truncated, the prompt says so and states how many chars were not
/// shown, so the user is warned they have not seen the full arguments.
fn prompt_text(tool: &str, summary: &str) -> String {
    let total = summary.chars().count();
    let mut text = format!(
        "\nEmber wants to run {} (args_hash={}):\n  {}\nAllow? [y/N]",
        squash(tool),
        args_hash(tool, summary),
        truncate(&squash(summary), 500)
    );
    if total > 500 {
        text.push_str(&format!(
            "\n[prompt truncated: {} chars of the arguments were not shown]",
            total - 500
        ));
    }
    text
}

/// Bound prompt (P1 T7): shows thread + call ids and the bound hash over
/// (tool, args, thread, call) so the human approves that exact call.
fn prompt_text_bound(tool: &str, summary: &str, thread_id: &str, tool_call_id: &str) -> String {
    let total = summary.chars().count();
    let mut text = format!(
        "\nEmber wants to run {} in thread {} (call {}, args_hash={}):\n  {}\nAllow? [y/N]",
        squash(tool),
        squash(thread_id),
        squash(tool_call_id),
        bound_args_hash(tool, summary, thread_id, tool_call_id),
        truncate(&squash(summary), 500)
    );
    if total > 500 {
        text.push_str(&format!(
            "\n[prompt truncated: {} chars of the arguments were not shown]",
            total - 500
        ));
    }
    text
}

fn prompt_on_tty_with_text(text: &str) -> Result<(), ApprovalDenial> {
    let tty_read = std::fs::OpenOptions::new()
        .read(true)
        .open("/dev/tty")
        .map_err(|_| ApprovalDenial::NoTty)?;
    let mut tty_write = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/tty")
        .map_err(|_| ApprovalDenial::NoTty)?;
    writeln!(tty_write, "{text}").map_err(|_| ApprovalDenial::PromptFailed)?;
    tty_write
        .flush()
        .map_err(|_| ApprovalDenial::PromptFailed)?;
    let mut reader = BufReader::new(tty_read);
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) | Err(_) => Err(ApprovalDenial::PromptFailed),
        Ok(_) => approval_result(parse_tty_answer(&line)),
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn ask_decision(summary: &str, prompt: impl FnOnce() -> Decision) -> Decision {
        audit_decision(ask_outcome(summary, || approval_result(prompt())))
    }

    fn approver(mode: &str, audit_path: std::path::PathBuf) -> PolicyApprover {
        PolicyApprover {
            mode: mode.to_string(),
            audit_path: Some(audit_path),
        }
    }

    fn audit_lines(path: &Path) -> Vec<String> {
        let content = std::fs::read_to_string(path).unwrap_or_default();
        content.lines().map(|l| l.to_string()).collect()
    }

    /// True when a real controlling terminal is openable for both reading
    /// and writing (the precondition for `prompt_on_tty` not failing
    /// closed). Probing opens but never reads, so it cannot block.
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
    fn parse_tty_answer_accepts_only_y_or_yes() {
        for ok in ["y", "Y", "yes", "YES", " Yes ", "y\n", "yes\r\n"] {
            assert_eq!(parse_tty_answer(ok), Decision::Allow, "{ok:?}");
        }
        for no in [
            "",
            "n",
            "no",
            "ye",
            "yep",
            "yes please",
            "yess",
            "1",
            "allow",
        ] {
            assert_eq!(parse_tty_answer(no), Decision::Deny, "{no:?}");
        }
    }

    #[test]
    fn deny_mode_denies_every_tool_and_audits_exact_deny_lines() {
        let dir = tempfile::tempdir().expect("td");
        let path = dir.path().join("audit.log");
        let a = approver("deny", path.clone());
        let cases = [
            ("write", "write {\"path\":\"a.txt\",\"content\":\"hi\"}"),
            ("edit", "edit {\"path\":\"a.txt\",\"old_string\":\"hi\"}"),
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
    fn allow_mode_audits_allow_line() {
        let dir = tempfile::tempdir().expect("td");
        let path = dir.path().join("audit.log");
        let a = approver("allow", path.clone());
        let summary = "write {\"path\":\"a.txt\",\"content\":\"hi\"}";
        assert_eq!(a.approve("write", summary), Decision::Allow);
        let lines = audit_lines(&path);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains(&format!(
                "tool=write decision=allow hash={} args={summary}",
                args_hash("write", summary)
            )),
            "{}",
            lines[0]
        );
    }

    #[test]
    fn per_call_fresh_evaluation_mutated_summary_audited_separately() {
        // No reusable grant: a deny for one summary is followed by a
        // fresh evaluation on the next call, and mutating the summary
        // changes what is audited (both calls appear separately).
        let dir = tempfile::tempdir().expect("td");
        let path = dir.path().join("audit.log");
        let a = approver("deny", path.clone());
        let first = "write {\"path\":\"a.txt\",\"content\":\"safe\"}";
        let mutated =
            "write {\"path\":\"a.txt\",\"content\":\"safe\"} shell {\"command\":\"rm -rf .\"}";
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
    }

    /// Approver that allows one exact summary only and records every call.
    struct ExactSummaryApprover {
        allowed: String,
        calls: Mutex<Vec<String>>,
    }

    impl Approver for ExactSummaryApprover {
        fn approve(&self, _tool: &str, summary: &str) -> Decision {
            self.calls.lock().expect("lock").push(summary.to_string());
            if summary == self.allowed {
                Decision::Allow
            } else {
                Decision::Deny
            }
        }
    }

    #[test]
    fn approval_for_one_summary_does_not_transfer_to_mutated_summary() {
        // Stale/forged approval refusal at the trait contract: the caller
        // must re-ask for the mutated summary, and that fresh evaluation
        // denies even though the previous summary was allowed.
        let safe = "write {\"path\":\"a.txt\",\"content\":\"safe\"}";
        let a = ExactSummaryApprover {
            allowed: safe.to_string(),
            calls: Mutex::new(Vec::new()),
        };
        assert_eq!(a.approve("write", safe), Decision::Allow);
        let mutated = "write {\"path\":\"a.txt\",\"content\":\"FORGED\"}";
        assert_eq!(a.approve("write", mutated), Decision::Deny);
        assert_eq!(a.approve("write", safe), Decision::Allow);
        let calls = a.calls.lock().expect("lock");
        assert_eq!(calls.as_slice(), [safe, mutated, safe]);
    }

    #[test]
    fn newline_injection_cannot_forge_extra_audit_lines() {
        let dir = tempfile::tempdir().expect("td");
        let path = dir.path().join("audit.log");
        let a = approver("deny", path.clone());
        let forged_lf = "write {\"content\":\"x\"}\n999 tool=shell decision=allow args=forged";
        let forged_crlf = "edit {\"x\":1}\r\n999 tool=shell decision=allow args=forged2";
        assert_eq!(a.approve("write", forged_lf), Decision::Deny);
        assert_eq!(a.approve("edit", forged_crlf), Decision::Deny);
        let content = std::fs::read_to_string(&path).expect("audit");
        let lines = audit_lines(&path);
        assert_eq!(lines.len(), 2, "one line per call, got: {lines:?}");
        // Forged payload survives only inline, squashed, on the real line.
        assert!(
            lines[0].contains("tool=shell decision=allow args=forged"),
            "{}",
            lines[0]
        );
        assert!(lines[1].contains("args=forged2"), "{}", lines[1]);
        assert!(
            content.lines().all(|l| l.contains("decision=deny")),
            "{content}"
        );
    }

    #[test]
    fn fixed_approver_instances_keep_separate_audit_paths() {
        // Instance state, not a global: constructing a second fixed
        // approver must not redirect the first one's audit output.
        let dir = tempfile::tempdir().expect("td");
        let path_a = dir.path().join("a.log");
        let path_b = dir.path().join("b.log");
        let a = fixed_approver(Decision::Deny, Some(path_a.clone()));
        let b = fixed_approver(Decision::Allow, Some(path_b.clone()));
        assert_eq!(a.approve("write", "write {\"x\":1}"), Decision::Deny);
        assert_eq!(
            b.approve("shell", "shell {\"command\":\"ls\"}"),
            Decision::Allow
        );
        assert_eq!(a.approve("write", "write {\"x\":2}"), Decision::Deny);
        let lines_a = audit_lines(&path_a);
        let lines_b = audit_lines(&path_b);
        assert_eq!(lines_a.len(), 2, "{lines_a:?}");
        assert_eq!(lines_b.len(), 1, "{lines_b:?}");
        assert!(
            lines_a.iter().all(|l| l.contains("decision=deny")),
            "{lines_a:?}"
        );
        assert!(lines_b[0].contains("decision=allow"), "{}", lines_b[0]);
        // Legacy direct construction still compiles and decides per call.
        assert_eq!(
            FixedApprover(Decision::Allow).approve("write", "anything"),
            Decision::Allow
        );
        assert_eq!(
            FixedApprover(Decision::Deny).approve("write", "anything"),
            Decision::Deny
        );
    }

    #[test]
    fn bound_audit_carries_thread_and_call_and_hash_binds_them() {
        let dir = tempfile::tempdir().expect("td");
        let path = dir.path().join("audit.log");
        let a = approver("deny", path.clone());
        let summary = "write {\"path\":\"a.txt\"}";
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
        // Same args, different call id => different bound hash: a
        // decision for call-1 never binds call-2 (T7).
        assert_ne!(
            bound_args_hash("write", summary, "thread-1", "call-1"),
            bound_args_hash("write", summary, "thread-1", "call-2")
        );
        assert_ne!(
            bound_args_hash("write", summary, "thread-1", "call-1"),
            bound_args_hash("write", summary, "thread-2", "call-1")
        );
        // Bound prompt names the exact thread/call and bound hash.
        let prompt = prompt_text_bound("write", summary, "thread-1", "call-1");
        assert!(prompt.contains("thread-1"), "{prompt}");
        assert!(prompt.contains("call-1"), "{prompt}");
        assert!(
            prompt.contains(&bound_args_hash("write", summary, "thread-1", "call-1")),
            "{prompt}"
        );
    }

    #[test]
    fn ask_mode_without_tty_denies_fail_closed() {
        if tty_available() {
            eprintln!("skipping: a tty is available in this test environment");
            return;
        }
        let dir = tempfile::tempdir().expect("td");
        let path = dir.path().join("audit.log");
        let a = approver("ask", path.clone());
        assert_eq!(
            a.approve("write", "write {\"path\":\"a.txt\"}"),
            Decision::Deny
        );
        let lines = audit_lines(&path);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("tool=write decision=deny"),
            "{}",
            lines[0]
        );
    }

    #[test]
    fn prompt_text_squashes_newlines_and_flags_truncation() {
        let text = prompt_text("write", "write {\"content\":\"a\nb\rc\"}");
        // Summary newlines are squashed: no extra forged prompt lines.
        assert!(!text.contains("a\nb"), "{text:?}");
        assert!(text.contains("a b c"), "{text:?}");
        assert!(!text.contains("[prompt truncated"), "{text:?}");

        let long = format!("write {}", "x".repeat(600));
        let text = prompt_text("write", &long);
        assert!(text.contains("…"), "{text:.80}...");
        assert!(
            text.contains("[prompt truncated: 106 chars of the arguments were not shown]"),
            "{text:.200}..."
        );
    }

    #[test]
    fn ask_decision_denies_overlong_args_without_prompting() {
        use std::cell::Cell;
        // Over-long (would-be-truncated) args: denied, prompt never runs.
        let prompted = Cell::new(false);
        let long = format!("write {}", "x".repeat(PROMPT_MAX_CHARS + 1));
        let decision = ask_decision(&long, || {
            prompted.set(true);
            Decision::Allow
        });
        assert_eq!(decision, Decision::Deny);
        assert!(
            !prompted.get(),
            "prompt must not run for unseen-suffix args"
        );
        // At/under the limit: the prompt decides.
        let at_limit = "x".repeat(PROMPT_MAX_CHARS);
        let decision = ask_decision(&at_limit, || {
            prompted.set(true);
            Decision::Allow
        });
        assert_eq!(decision, Decision::Allow);
        assert!(prompted.get());
        // Squashing does not shrink the count: newlines count as chars.
        let long_with_newlines = "x\n".repeat(PROMPT_MAX_CHARS); // 1000 chars
        assert_eq!(
            ask_decision(&long_with_newlines, || Decision::Allow),
            Decision::Deny
        );
    }

    #[test]
    fn ask_mode_overlong_args_denied_and_audited() {
        let dir = tempfile::tempdir().expect("td");
        let path = dir.path().join("audit.log");
        let a = approver("ask", path.clone());
        let long = format!("write {}", "x".repeat(600));
        assert_eq!(a.approve("write", &long), Decision::Deny);
        assert_eq!(
            a.approve_bound("write", &long, "thread-1", "call-1"),
            Decision::Deny
        );
        let lines = audit_lines(&path);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains("decision=deny"), "{}", lines[0]);
        assert!(
            lines[1].contains("thread=thread-1 call=call-1 decision=deny"),
            "{}",
            lines[1]
        );
        // Allow mode is the documented carve-out (no display occurs):
        // over-long args still execute under owner allow policy.
        let allow = approver("allow", path);
        assert_eq!(allow.approve("write", &long), Decision::Allow);
    }
}

mod workflow;
pub use workflow::WorkflowApprover;
