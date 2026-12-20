use super::{metadata, Class, BUILTINS, TOOL_NAMES};
use crate::approver::{Approver, Decision, FixedApprover};
use crate::store::{Db, SqliteConversationStore, SqliteStateStore};
use crate::tools::{all_tools, worker_tools, workflow_tools, workspace::Workspace};
use infinity_agent_core::{
    system::{local::ChannelSender, NoRapHttp},
    tools::Tool,
};
use std::{collections::BTreeSet, sync::Arc};

type Tools = Vec<Box<dyn Tool<ChannelSender>>>;

fn check(tools: &Tools, expected: &[&str]) {
    let names = tools.iter().map(|t| t.name()).collect::<BTreeSet<_>>();
    assert_eq!(names.len(), tools.len(), "duplicate runtime registration");
    assert_eq!(names.len(), expected.len());
    assert_eq!(names, expected.iter().copied().collect());
    for name in names {
        assert!(metadata(name).is_some(), "{name}");
    }
}

#[test]
fn upstream_builtin_names_match_the_catalog() {
    use infinity_agent_core::tools::{
        cancel_subscription::CancelSubscriptionTool, sleep::SleepUntilEventOrInputTool, thread::*,
    };
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("registry.db")).unwrap();
    let store = || SqliteConversationStore::new(db.clone());
    // The pinned agent core constructs this set after resolving root/worker tools.
    let tools: Tools = vec![
        Box::new(SpawnThreadTool {
            conversation_store: store(),
        }),
        Box::new(ReportToParentTool {
            conversation_store: store(),
        }),
        Box::new(CloseThreadTool::<_, NoRapHttp> {
            conversation_store: store(),
            rap_notifier: None,
        }),
        Box::new(SendMessageToChildTool {
            conversation_store: store(),
        }),
        Box::new(CancelSubscriptionTool::<_, NoRapHttp> {
            state_store: SqliteStateStore(db.clone()),
            rap_notifier: None,
        }),
        Box::new(SleepUntilEventOrInputTool),
    ];
    check(&tools, BUILTINS);
}

#[test]
fn root_worker_and_workflow_registries_are_classified() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("registry.db")).unwrap();
    let ws = Arc::new(Workspace::new(dir.path().to_owned()));
    let approver: Arc<dyn Approver> = Arc::new(FixedApprover(Decision::Deny));
    let root = || {
        all_tools(
            &ws,
            &approver,
            &db,
            dir.path().to_owned(),
            40,
            tokio::sync::mpsc::unbounded_channel().0,
        )
    };
    check(&root(), TOOL_NAMES);
    check(
        &worker_tools(&ws, &approver, &db, 40),
        &["read", "list", "search"],
    );
    let mut role = db.active_agent_role("reviewer").unwrap().unwrap();
    role.tools_json = serde_json::to_string(TOOL_NAMES).unwrap();
    role.permissions_json =
        serde_json::json!({"fs":{"read":["**"],"write":["**"]},"approvals":{"write_local":"ask"}})
            .to_string();
    check(
        &workflow_tools(root(), &db, "thread", &role, &ws),
        &["read", "list", "search", "write", "edit", "complete_node"],
    );
    assert_eq!(metadata("complete_node"), Some((Class::WriteLocal, false)));
    assert_eq!(metadata("shell"), Some((Class::Exec, true)));
    assert_eq!(metadata("remember"), Some((Class::MemoryWrite, false)));
    assert_eq!(
        metadata("workflow_approve"),
        Some((Class::ExternalAction, true))
    );
}
