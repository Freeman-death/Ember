//! `TuiApprover` (P4 §2/§10): implements the existing bound
//! `Approver::approve_bound` over the ratatui dialog WITHOUT changing
//! its signature or audit format. `tests/p1_approvals.rs` must pass
//! unmodified; the audit line written here is byte-identical in shape
//! to `PolicyApprover`'s (same `write_audit`/`write_audit_bound`
//! helpers, same bound hash).
//!
//! Threading (the §10 approver-threading risk, solved in the TUI
//! layer): `approve_bound` is synchronous and is called from tool
//! execution on the turn-driving task. It publishes a pending request
//! into the shared [`ApprovalSlot`] and blocks on a condvar. The TUI
//! host runs on its own std thread (terminal + key reader), polls the
//! slot, shows the dialog in `App`, and answers via
//! [`ApprovalSlot::decide`] — so blocking the driver thread never
//! blocks the UI. `Session` stays `!Send` on the main task; no
//! signature changes upstream.
//!
//! Fail-closed rules preserved from `PolicyApprover`:
//! - mode `allow`/`deny` decide without a dialog (still audited);
//! - ask mode with squashed args over `PROMPT_MAX_CHARS` denies
//!   without prompting (the P1 T7 rule — the dialog only ever shows
//!   args that fit the full-display rule, and it shows them whole);
//! - if the slot is closed (UI gone) the decision is `Deny`.

use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};

use crate::approver::{
    bound_args_hash, squash, write_audit, write_audit_bound, Approver, Decision, PROMPT_MAX_CHARS,
};
use crate::tui::app::ApprovalView;

/// One pending approval request published by `TuiApprover`.
#[derive(Clone, Debug)]
pub struct ApprovalRequest {
    pub view: ApprovalView,
    pub bound: bool,
}

struct SlotInner {
    pending: Option<ApprovalRequest>,
    decision: Option<Decision>,
    closed: bool,
}

/// Shared hand-off between the blocking approver and the UI thread.
pub struct ApprovalSlot {
    inner: Mutex<SlotInner>,
    ready: Condvar,
}

impl ApprovalSlot {
    /// Lock, recovering from poison (a panicked holder must not
    /// cascade: the slot state stays consistent under the mutex,
    /// and `ask` fails closed on `closed`/missing decision).
    fn lock(&self) -> std::sync::MutexGuard<'_, SlotInner> {
        match self.inner.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    pub fn new() -> Self {
        Self {
            inner: Mutex::new(SlotInner {
                pending: None,
                decision: None,
                closed: false,
            }),
            ready: Condvar::new(),
        }
    }

    /// UI side: take the pending request (if any) to display.
    pub fn take_pending(&self) -> Option<ApprovalRequest> {
        let mut g = self.lock();
        g.pending.take()
    }

    /// UI side: answer the pending request.
    pub fn decide(&self, decision: Decision) {
        let mut g = self.lock();
        g.decision = Some(decision);
        self.ready.notify_all();
    }

    /// UI side teardown: any blocked approver denies (fail-closed).
    pub fn close(&self) {
        let mut g = self.lock();
        g.closed = true;
        self.ready.notify_all();
    }

    /// Bridged ask (slice 6 client mode): publish a request built by
    /// another transport and block for the UI's decision. Returns
    /// `Deny` when closed (fail-closed).
    pub fn ask(&self, request: ApprovalRequest) -> Decision {
        let mut g = self.lock();
        if g.closed {
            return Decision::Deny;
        }
        g.pending = Some(request);
        g.decision = None;
        while g.decision.is_none() && !g.closed {
            g = match self.ready.wait(g) {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
        g.pending = None;
        g.decision.take().unwrap_or(Decision::Deny)
    }
}

impl Default for ApprovalSlot {
    fn default() -> Self {
        Self::new()
    }
}

/// Approver for the TUI path. Auditing is identical to
/// `PolicyApprover` (same helpers/format); only the prompt transport
/// differs (dialog over the terminal UI instead of `/dev/tty` text).
pub struct TuiApprover {
    pub mode: String,
    pub audit_path: Option<PathBuf>,
    pub slot: Arc<ApprovalSlot>,
}

impl TuiApprover {
    fn mode_decision(&self) -> Option<Decision> {
        if self.mode == "allow" {
            Some(Decision::Allow)
        } else if self.mode == "deny" {
            Some(Decision::Deny)
        } else {
            None
        }
    }

    fn ask_decision(&self, tool: &str, summary: &str, hash: String) -> Decision {
        // P1 T7 ask-mode rule, intact: overlong squashed args cannot
        // be shown in full ⇒ deny without prompting.
        if squash(summary).chars().count() > PROMPT_MAX_CHARS {
            return Decision::Deny;
        }
        self.slot.ask(ApprovalRequest {
            view: ApprovalView {
                tool: tool.to_string(),
                summary: summary.to_string(),
                thread_id: String::new(),
                tool_call_id: String::new(),
                bound_hash: hash,
            },
            bound: false,
        })
    }
}

impl Approver for TuiApprover {
    fn interactive(&self) -> Option<Box<dyn Approver>> {
        if self.mode != "deny" {
            Some(Box::new(Self {
                mode: "ask".into(),
                audit_path: self.audit_path.clone(),
                slot: self.slot.clone(),
            }))
        } else {
            None
        }
    }

    fn approve(&self, tool: &str, summary: &str) -> Decision {
        let decision = match self.mode_decision() {
            Some(d) => d,
            None => self.ask_decision(tool, summary, crate::approver::args_hash(tool, summary)),
        };
        if let Some(path) = &self.audit_path {
            if write_audit(path, tool, summary, decision).is_err() {
                return Decision::Deny;
            }
        }
        decision
    }

    fn approve_bound(
        &self,
        tool: &str,
        summary: &str,
        thread_id: &str,
        tool_call_id: &str,
    ) -> Decision {
        let decision = match self.mode_decision() {
            Some(d) => d,
            None => {
                if squash(summary).chars().count() > PROMPT_MAX_CHARS {
                    Decision::Deny
                } else {
                    self.slot.ask(ApprovalRequest {
                        view: ApprovalView {
                            tool: tool.to_string(),
                            summary: summary.to_string(),
                            thread_id: thread_id.to_string(),
                            tool_call_id: tool_call_id.to_string(),
                            bound_hash: bound_args_hash(tool, summary, thread_id, tool_call_id),
                        },
                        bound: true,
                    })
                }
            }
        };
        if let Some(path) = &self.audit_path {
            if write_audit_bound(path, tool, summary, thread_id, tool_call_id, decision).is_err() {
                return Decision::Deny;
            }
        }
        decision
    }
}
