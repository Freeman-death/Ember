//! Tool approval: read-only tools run automatically; mutating tools
//! (write/edit/shell/delayed job) go through an `Approver`. The default
//! terminal approver prompts on `/dev/tty` (so it works even when stdin is
//! piped) and fails closed if no terminal is available. Every decision is
//! appended to an audit log in the data dir. Approval is bound to the exact
//! tool name + arguments shown in the prompt; it is never stored as a
//! blanket grant.

use std::io::{BufRead, BufReader, Write};
use std::sync::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny,
}

pub trait Approver: Send + Sync {
    fn approve(&self, tool: &str, summary: &str) -> Decision;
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
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let line = format!(
                "{} tool={} decision={} args={}\n",
                crate::store::now_unix(),
                tool,
                if decision == Decision::Allow {
                    "allow"
                } else {
                    "deny"
                },
                summary.replace('\n', " ")
            );
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = f.write_all(line.as_bytes());
            }
        }
    }
}

impl Approver for PolicyApprover {
    fn approve(&self, tool: &str, summary: &str) -> Decision {
        let decision = if self.is_auto_allow() {
            Decision::Allow
        } else if self.is_auto_deny() {
            Decision::Deny
        } else {
            prompt_on_tty(tool, summary)
        };
        self.audit(tool, summary, decision);
        decision
    }
}

/// Test / one-shot approver with a fixed decision.
pub struct FixedApprover(pub Decision);
static FIXED_AUDIT: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);

impl Approver for FixedApprover {
    fn approve(&self, tool: &str, summary: &str) -> Decision {
        if let Ok(guard) = FIXED_AUDIT.lock() {
            if let Some(path) = guard.as_ref() {
                let line = format!(
                    "{} tool={} decision={} args={}\n",
                    crate::store::now_unix(),
                    tool,
                    if self.0 == Decision::Allow {
                        "allow"
                    } else {
                        "deny"
                    },
                    summary.replace('\n', " ")
                );
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                {
                    let _ = f.write_all(line.as_bytes());
                }
            }
        }
        self.0
    }
}

pub fn fixed_approver(decision: Decision, audit_path: Option<std::path::PathBuf>) -> FixedApprover {
    if let Ok(mut guard) = FIXED_AUDIT.lock() {
        *guard = audit_path;
    }
    FixedApprover(decision)
}

fn prompt_on_tty(tool: &str, summary: &str) -> Decision {
    let tty_read = match std::fs::OpenOptions::new().read(true).open("/dev/tty") {
        Ok(f) => f,
        Err(_) => return Decision::Deny, // fail closed without a terminal
    };
    let mut tty_write = match std::fs::OpenOptions::new().write(true).open("/dev/tty") {
        Ok(f) => f,
        Err(_) => return Decision::Deny,
    };
    let _ = writeln!(
        tty_write,
        "\nEmber wants to run {tool}:\n  {}\nAllow? [y/N]",
        truncate(summary, 500)
    );
    let _ = tty_write.flush();
    let mut reader = BufReader::new(tty_read);
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(_) => {
            let answer = line.trim().to_lowercase();
            if answer == "y" || answer == "yes" {
                Decision::Allow
            } else {
                Decision::Deny
            }
        }
        Err(_) => Decision::Deny,
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}
