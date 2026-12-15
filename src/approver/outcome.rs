use super::Decision;

/// Why an approval was denied, when the prompt transport can identify it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalDenial {
    Declined,
    Policy,
    NoTty,
    Unreviewable,
    PromptFailed,
}

impl ApprovalDenial {
    pub(crate) fn tool_error(self, tool: &str) -> String {
        match self {
            Self::Declined => format!("Error: user denied {tool} tool execution"),
            Self::Policy => format!("Error: permission policy denied {tool} tool execution"),
            Self::NoTty => format!("Error: cannot ask without a TTY. {tool} tool execution denied"),
            Self::Unreviewable => {
                format!("Error: arguments exceed the approval display limit. {tool} tool execution denied")
            }
            Self::PromptFailed => {
                format!("Error: approval did not complete. {tool} tool execution denied")
            }
        }
    }
}

pub(super) fn approval_result(decision: Decision) -> Result<(), ApprovalDenial> {
    match decision {
        Decision::Allow => Ok(()),
        Decision::Deny => Err(ApprovalDenial::Declined),
    }
}

pub(super) fn audit_decision(result: Result<(), ApprovalDenial>) -> Decision {
    if result.is_ok() {
        Decision::Allow
    } else {
        Decision::Deny
    }
}
