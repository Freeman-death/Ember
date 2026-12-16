use super::*;
use crate::provider::FAKE_PROVIDER_ID;
use infinity_provider_protocol::{
    CompletionError, CompletionRequest, ModelEntry, ModelProvider, ModelStream,
};

#[derive(Default)]
struct Catalog(ScriptedProvider);

#[async_trait::async_trait]
impl ModelProvider for Catalog {
    async fn list_models(
        &self,
    ) -> Result<Vec<ModelEntry>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(["alpha", "beta"]
            .map(|name| ModelEntry {
                model_id: name.into(),
                ..ScriptedProvider::entry()
            })
            .into())
    }
    async fn invoke_model(
        &self,
        model: &str,
        request: CompletionRequest,
    ) -> Result<ModelStream, CompletionError> {
        self.0.invoke_model(model, request).await
    }
}

#[tokio::test]
async fn workflow_models_pinned_usage_and_builtins() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let config = AppConfig {
                workspace: dir.path().into(),
                data_dir: dir.path().into(),
                db_path: dir.path().join("db"),
                user_skills_dir: dir.path().into(),
                settings: Default::default(),
                fake_model: true,
                permission_mode: "deny".into(),
                budget: Default::default(),
            };
            let db = Db::open(&config.db_path).unwrap();
            let catalog = Arc::new(Catalog::default());
            let mut registry = ProviderRegistry::new();
            registry.register(FAKE_PROVIDER_ID, "Test", catalog.clone());
            let registry = Arc::new(registry);
            for (name, requested, expected) in
                [("architect", None, "alpha"), ("qa", Some("beta"), "beta")]
            {
                let mut role = db.active_agent_role(name).unwrap().unwrap();
                role.model = "alpha".into();
                let mut session = WorkflowSession::start(
                    &config,
                    db.clone(),
                    role,
                    requested.map(str::to_owned),
                    registry.clone(),
                    None,
                )
                .await
                .unwrap();
                session.turn("Hello").await.unwrap();
                let id = session.thread_id().to_owned();
                session.shutdown().await;
                let model: String = db
                    .lock()
                    .unwrap()
                    .query_row(
                        "SELECT model FROM message_usage WHERE thread_id=?1",
                        [&id],
                        |row| row.get(0),
                    )
                    .unwrap();
                assert_eq!(model, expected);
            }
            let role = db.active_agent_role("qa").unwrap().unwrap();
            assert!(WorkflowSession::start(
                &config,
                db,
                role,
                Some("unknown".into()),
                registry,
                None
            )
            .await
            .is_err());
            let requests = catalog.0.requests.lock().unwrap();
            assert!(requests.len() >= 2);
            for request in requests.iter() {
                assert_eq!(request.tools_offered, ["complete_node"]);
            }
        })
        .await;
}

#[test]
fn main_prompt_changes_leave_selected_profiles_intact() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("db")).unwrap();
    db.create_agent_profile("personal", "Personal", "custom", None)
        .unwrap();
    db.select_agent_profile("personal").unwrap();
    let mut role = db.active_agent_role("main").unwrap().unwrap();
    role.system_prompt = "new main".into();
    let mut next = db.edit_agent_role(&role).unwrap();
    assert_eq!(
        db.agent_profile("default").unwrap().system_prompt,
        "new main"
    );
    assert_eq!(db.selected_agent_profile_id().unwrap(), "personal");
    assert_eq!(
        db.agent_profile("personal").unwrap().system_prompt,
        "custom"
    );
    db.edit_agent_profile("default", None, Some("newer"), None)
        .unwrap();
    next.model = "alpha".into();
    db.edit_agent_role(&next).unwrap();
    assert_eq!(db.agent_profile("default").unwrap().system_prompt, "newer");
}

#[tokio::test]
async fn strict_main_and_role_round_limits() {
    use crate::provider::{DynamicModelSource, ModelSelection};
    use infinity_agent_core::system::ModelSource;
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("db")).unwrap();
    let mut registry = ProviderRegistry::new();
    registry.register(FAKE_PROVIDER_ID, "Test", Arc::new(Catalog::default()));
    let source = DynamicModelSource {
        registry: Arc::new(registry),
        selection: Arc::new(std::sync::Mutex::new(ModelSelection {
            provider_id: FAKE_PROVIDER_ID.into(),
            model_id: Some("unknown".into()),
        })),
        db: db.clone(),
        role_model: Some("unknown".into()),
    };
    let thread = ThreadId::from("test".to_owned());
    assert!(source.resolve(&thread).await.is_err());
    source.selection.lock().unwrap().model_id = Some("alpha".into());
    assert_eq!(source.resolve(&thread).await.unwrap().model_id, "alpha");
    for budgets in [r#"{"rounds":1}"#, r#"{"tokens":500}"#, r#"{"cost":0.5}"#] {
        let selection = source.selection.lock().unwrap().clone();
        let pinned = WorkflowModel::pin(&source.registry, selection, db.clone(), budgets)
            .await
            .unwrap();
        assert!(pinned.resolve(&thread).await.is_ok());
        let model = pinned.resolve(&thread).await.unwrap();
        let _first = model
            .provider
            .invoke_model(&model.model_id, CompletionRequest::default())
            .await
            .unwrap();
        assert!(model
            .provider
            .invoke_model(&model.model_id, CompletionRequest::default())
            .await
            .is_err());
        assert!(pinned.resolve(&thread).await.is_err());
    }
}
