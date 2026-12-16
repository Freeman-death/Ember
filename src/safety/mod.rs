//! Workflow briefs can contain arbitrary upstream model output. Conservatively
//! treat every attempt as tainted, even across restarts and downstream edges.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Class {
    ReadLocal,
    WriteLocal,
    Exec,
    ExternalAction,
    MemoryWrite,
}

pub const BUILTINS: &[&str] = &[
    "spawn_thread",
    "report_to_parent",
    "close_thread",
    "send_message_to_child",
    "cancel_subscription",
    "sleep_until_event_or_input",
];

pub fn metadata(name: &str) -> Option<(Class, bool)> {
    use Class::{Exec, ExternalAction, MemoryWrite, ReadLocal, WriteLocal};
    Some(match name {
        "read" | "list" | "search" | "load_skill" | "workflow_status" | "run_status" => {
            (ReadLocal, true)
        }
        "write" | "edit" => (WriteLocal, true),
        "shell" | "run_delayed_job" => (Exec, true),
        "remember" => (MemoryWrite, false),
        "workflow_create" | "workflow_approve" | "workflow_promote" | "workflow_preview"
        | "stop_child" | "run_start" | "run_command" => (ExternalAction, true),
        "complete_node" => (ExternalAction, false),
        _ if BUILTINS.contains(&name) => (ExternalAction, true),
        _ => return None,
    })
}

#[test]
fn registry_is_classified() {
    for name in crate::tools::TOOL_NAMES.iter().chain(BUILTINS) {
        assert!(metadata(name).is_some(), "{name}");
    }
    assert!(metadata("unregistered").is_none());
}

/// A workflow brief can carry raw text even if it came from another node.
/// Do not infer trust from the absence of a marker in a model-generated value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Owner,
    Workflow,
    LocalTool,
    ExternalUntrusted,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Trust {
    tainted: bool,
}

impl Trust {
    pub fn ingest(&mut self, source: Source) {
        self.tainted |= matches!(source, Source::ExternalUntrusted);
    }

    pub fn workflow_attempt() -> Self {
        // Also covers restart, rerun, and foreach fan-out from tainted artifacts.
        let mut trust = Self::default();
        trust.ingest(Source::ExternalUntrusted);
        trust
    }

    pub fn requires_review(self, class: Class) -> bool {
        self.tainted && class != Class::ReadLocal
    }
}

#[test]
fn inherited_taint_is_sticky() {
    let mut parent = Trust::default();
    assert!(!parent.requires_review(Class::WriteLocal));
    parent.ingest(Source::ExternalUntrusted);
    let mut child = parent;
    child.ingest(Source::Owner);
    child.ingest(Source::Workflow);
    child.ingest(Source::LocalTool);
    assert!(child.requires_review(Class::WriteLocal));
    assert!(child.requires_review(Class::MemoryWrite));
    assert!(!child.requires_review(Class::ReadLocal));
}
