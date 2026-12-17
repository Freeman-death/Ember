//! Trust labels, durable provenance and exact-call capability narrowing.
mod gate;
pub(crate) mod trust;
pub(crate) use gate::authorize;
#[cfg(test)]
mod offline;
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Class {
    ReadLocal,
    WriteLocal,
    Network,
    SecretBearing,
    Exec,
    ExternalAction,
    MemoryWrite,
}

mod registry;
pub use registry::TOOL_NAMES;
pub use registry::{metadata, BUILTINS};
pub(crate) use registry::{Classified, Id, Registry};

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

#[cfg(test)]
mod tests;
