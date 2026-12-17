//! Every registration needs a closed Id. The catalog generates names and
//! metadata together, including the upstream tools injected outside Ember.
use super::Class;
use infinity_agent_core::{system::local::ChannelSender, tools::Tool};

pub(crate) trait Classified: Tool<ChannelSender> {
    fn catalog_id(&self) -> Id;
}

macro_rules! catalog {
    ($( $id:ident $(($ty:path))? => ($name:literal, $class:ident, $untrusted:literal) ),+;
     $( $builtin:literal => ($bclass:ident, $buntrusted:literal) ),+;
     $complete:literal => ($cclass:ident, $cuntrusted:literal)) => {
        pub const TOOL_NAMES: &[&str] = &[$($name),+];
        pub const BUILTINS: &[&str] = &[$($builtin),+];

        #[derive(Clone, Copy)]
        pub(crate) enum Id { $($id,)+ Complete }

        $($(impl Classified for $ty {
            fn catalog_id(&self) -> Id { Id::$id }
        })?)+

        impl Id {
            pub(crate) fn name(self) -> &'static str {
                match self { $(Self::$id => $name,)+ Self::Complete => $complete }
            }
            pub(crate) fn lookup(name: &str) -> Option<Self> {
                match name { $($name => Some(Self::$id),)+ $complete => Some(Self::Complete), _ => None }
            }
        }

        /// Returns the capability class and whether output may contain untrusted data.
        pub fn metadata(name: &str) -> Option<(Class, bool)> {
            match name {
                $($name => Some((Class::$class, $untrusted)),)+
                $($builtin => Some((Class::$bclass, $buntrusted)),)+
                $complete => Some((Class::$cclass, $cuntrusted)),
                _ => None,
            }
        }
    };
}

catalog! {
    Read(crate::tools::local::ReadTool) => ("read", ReadLocal, true),
    List(crate::tools::local::ListTool) => ("list", ReadLocal, true),
    Search(crate::tools::local::SearchTool) => ("search", ReadLocal, true),
    Write(crate::tools::local::WriteTool) => ("write", WriteLocal, true),
    Edit(crate::tools::local::EditTool) => ("edit", WriteLocal, true),
    Shell(crate::tools::local::ShellTool) => ("shell", Exec, true),
    DelayedJob(crate::tools::job::DelayedJobTool) => ("run_delayed_job", Exec, true),
    StopChild(crate::tools::subagent::StopChildTool) => ("stop_child", WriteLocal, true),
    Remember(crate::tools::memory::RememberTool) => ("remember", MemoryWrite, false),
    LoadSkill(crate::tools::skill::LoadSkillTool) => ("load_skill", ReadLocal, true),
    WorkflowCreate(crate::tools::workflow::WorkflowCreateTool) => ("workflow_create", ExternalAction, true),
    WorkflowStatus(crate::tools::workflow::WorkflowStatusTool) => ("workflow_status", ReadLocal, true),
    WorkflowApprove(crate::tools::workflow::WorkflowApproveTool) => ("workflow_approve", ExternalAction, true),
    WorkflowPromote(crate::tools::workflow::WorkflowPromoteTool) => ("workflow_promote", ExternalAction, true),
    WorkflowPreview(crate::tools::workflow::WorkflowPreviewTool) => ("workflow_preview", ExternalAction, true),
    RunStart => ("run_start", ExternalAction, true),
    RunStatus => ("run_status", ReadLocal, true),
    RunCommand => ("run_command", ExternalAction, true);
    "spawn_thread" => (WriteLocal, true),
    "report_to_parent" => (WriteLocal, true),
    "close_thread" => (WriteLocal, true),
    "send_message_to_child" => (WriteLocal, true),
    "cancel_subscription" => (WriteLocal, true),
    "sleep_until_event_or_input" => (WriteLocal, true);
    "complete_node" => (WriteLocal, false)
}

#[derive(Default)]
pub(crate) struct Registry(Vec<Box<dyn Tool<ChannelSender>>>);

impl Registry {
    pub(crate) fn push(&mut self, tool: impl Classified + 'static) {
        // Never advertise a tool under another declaration.
        if tool.name() == tool.catalog_id().name() {
            self.0.push(Box::new(tool));
        }
    }

    pub(crate) fn finish(self) -> Vec<Box<dyn Tool<ChannelSender>>> {
        self.0
    }
}
