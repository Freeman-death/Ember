//! Capability narrowing at Ember's exact-call approval boundary.
use super::{metadata, trust, Class};
use crate::approver::{ApprovalDenial, Approver};
use crate::store::Db;

fn sensitive(class: Class) -> bool {
    match class {
        // Local exec has no enforced network sandbox in this release.
        Class::Exec
        | Class::Network
        | Class::ExternalAction
        | Class::SecretBearing
        | Class::MemoryWrite => true,
        Class::ReadLocal | Class::WriteLocal => false,
    }
}

/// Ordinary calls retain their existing approval policy. Remember and
/// workflow creation were previously available without a prompt when clean.
pub(crate) fn authorize(
    db: &Db,
    approver: &dyn Approver,
    tool: &str,
    summary: &str,
    thread: &str,
    call: &str,
) -> Result<(), ApprovalDenial> {
    let (class, _) = metadata(tool).ok_or(ApprovalDenial::Policy)?;
    if sensitive(class) {
        let reason = {
            let conn = db.lock().map_err(|_| ApprovalDenial::Policy)?;
            trust::reason(&conn, thread).map_err(|_| ApprovalDenial::Policy)?
        };
        if let Some(reason) = reason {
            if call.is_empty() || thread.is_empty() || summary.chars().any(char::is_control) {
                return Err(ApprovalDenial::Unreviewable);
            }
            let detail = format!("Tainted context ({reason}). Exact action: {summary}");
            return approver
                .interactive()
                .ok_or(ApprovalDenial::Policy)?
                .approve_bound_result(tool, &detail, thread, call);
        }
    }
    if matches!(tool, "remember" | "workflow_create") {
        return Ok(());
    }
    approver.approve_bound_result(tool, summary, thread, call)
}
