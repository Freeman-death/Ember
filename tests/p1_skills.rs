//! P1 slice-6 skill-import exit tests (T9): discovery from
//! `<workspace>/.ember/skills` + the user skills dir (frontmatter only,
//! read-only, no secrets copied); explicit per-thread activation only
//! (no auto-activation); a sibling thread stays unactivated.

use ember::agent::Session;
use ember::approver::{Approver, Decision};
use ember::config::{AppConfig, BudgetConfig, Settings};
use ember::provider::RecordedRequest;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const ALPHA_BODY: &str = "ALPHA_SKILL_BODY do the alpha thing";
const BETA_BODY: &str = "BETA_SKILL_BODY do the beta thing";

#[derive(Default)]
struct CountingApprover {
    calls: Arc<Mutex<Vec<String>>>,
}

impl Approver for CountingApprover {
    fn approve(&self, tool: &str, summary: &str) -> Decision {
        self.calls.lock().unwrap().push(format!("{tool} {summary}"));
        Decision::Allow
    }
}

fn run_in_runtime<F: Future>(fut: F) -> F::Output {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let local = tokio::task::LocalSet::new();
    local.block_on(&runtime, fut)
}

fn write_skill(root: &Path, name: &str, description: &str, body: &str) {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        format!(
            "---\nname: {name}\ndescription: {description}\nsecret: never-copied\n---\n{body}\n"
        ),
    )
    .unwrap();
}

fn fixtures(dirs: &tempfile::TempDir) -> (PathBuf, PathBuf) {
    let workspace = dirs.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("hello.txt"), "hello from workspace\n").unwrap();
    let user_skills = dirs.path().join("user-skills");
    std::fs::create_dir_all(&user_skills).unwrap();
    write_skill(
        &workspace.join(".ember/skills"),
        "alpha",
        "Alpha skill",
        ALPHA_BODY,
    );
    write_skill(&user_skills, "beta", "Beta skill", BETA_BODY);
    // Invalid skill (no name) must be skipped.
    let bad = user_skills.join("bad");
    std::fs::create_dir_all(&bad).unwrap();
    std::fs::write(bad.join("SKILL.md"), "no frontmatter").unwrap();
    (workspace, user_skills)
}

struct Harness {
    session: Session,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    db_path: PathBuf,
}

async fn start(
    workspace: PathBuf,
    user_skills: PathBuf,
    data_dir: PathBuf,
    db_path: PathBuf,
) -> Harness {
    std::fs::create_dir_all(&data_dir).unwrap();
    let approver = Arc::new(CountingApprover::default());
    let config = AppConfig {
        data_dir,
        db_path: db_path.clone(),
        workspace,
        user_skills_dir: user_skills,
        fake_model: true,
        permission_mode: "allow".to_string(),
        settings: Arc::new(Mutex::new(Settings::default())),
        budget: BudgetConfig::default(),
    };
    let session = Session::start(config, approver, None, None)
        .await
        .expect("session start");
    let requests = session
        .scripted
        .as_ref()
        .expect("fake session exposes scripted provider")
        .requests
        .clone();
    Harness {
        session,
        requests,
        db_path,
    }
}

fn child_rows(db_path: &PathBuf) -> Vec<String> {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    let mut stmt = conn
        .prepare("SELECT thread_id FROM threads WHERE parent_thread_id IS NOT NULL ORDER BY rowid")
        .unwrap();
    let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
    rows.map(|r| r.unwrap()).collect()
}

/// T9-A: discovery lists workspace + user skills, frontmatter only.
#[test]
fn discovery_lists_frontmatter_only() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let (workspace, user_skills) = fixtures(&dirs);
        let h = start(
            workspace,
            user_skills,
            dirs.path().join("data"),
            dirs.path().join("data/ember.db"),
        )
        .await;
        let skills = h.session.db.list_skills().unwrap();
        let names: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["alpha", "beta"], "both discovered, bad skipped");
        for s in &skills {
            assert!(!s.description.contains("never-copied"), "no secrets copied");
            assert_eq!(s.body_hash.len(), 16, "only a body hash is stored");
        }
        h.session.shutdown().await;
    });
}

/// T9-B: root catalogue shows names/descriptions but no bodies until
/// explicit activation; load_skill then injects the body next resolve.
#[test]
fn catalogue_without_body_until_activation() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let (workspace, user_skills) = fixtures(&dirs);
        let mut h = start(
            workspace,
            user_skills,
            dirs.path().join("data"),
            dirs.path().join("data/ember.db"),
        )
        .await;

        h.session.send_and_drive("hello").await.expect("turn 1");
        let first = h.requests.lock().unwrap().clone();
        let root_preamble = first[0].preamble.clone();
        assert!(
            root_preamble.contains("alpha") && root_preamble.contains("beta"),
            "catalogue lists both names: {root_preamble}"
        );
        assert!(
            !root_preamble.contains(ALPHA_BODY) && !root_preamble.contains(BETA_BODY),
            "no skill body before activation: {root_preamble}"
        );

        // Activate alpha explicitly via the tool.
        h.session
            .send_and_drive("load skill alpha")
            .await
            .expect("load skill turn");
        let activated = h
            .session
            .db
            .activated_skills(&h.session.thread_id())
            .unwrap();
        assert_eq!(
            activated
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["alpha"],
            "alpha activated for this thread"
        );

        // A fresh resolve for this thread now carries alpha's body only.
        let src = ember::agent::EmberThreadConfigSource {
            profile_id: std::rc::Rc::new(std::cell::RefCell::new(h.session.profile_id())),
            db: h.session.db.clone(),
            workspace: Arc::new(ember::tools::local::Workspace::new(
                h.session.config.workspace.clone(),
            )),
            approver: Arc::new(CountingApprover::default()),
            child_max_tool_calls: 40,
            data_dir: h.session.config.data_dir.clone(),
            stop_sender: h.session.stop_sender.clone(),
        };
        use infinity_agent_core::system::ThreadConfigSource as _;
        let cfg = src
            .resolve(&infinity_agent_core::ThreadId::from(h.session.thread_id()))
            .await
            .expect("resolve after activation");
        let prompt = cfg.extra_system_prompt.unwrap_or_default();
        assert!(prompt.contains(ALPHA_BODY), "alpha body injected: {prompt}");
        assert!(
            !prompt.contains(BETA_BODY),
            "beta body not injected (not activated): {prompt}"
        );

        h.session.shutdown().await;
    });
}

/// T9-C: sibling worker thread stays unactivated even after root activation.
#[test]
fn sibling_worker_stays_unactivated() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let (workspace, user_skills) = fixtures(&dirs);
        let mut h = start(
            workspace,
            user_skills,
            dirs.path().join("data"),
            dirs.path().join("data/ember.db"),
        )
        .await;

        h.session
            .activate_skill_for_current_thread("alpha")
            .expect("activate alpha on root");
        h.session
            .send_and_drive("spawn worker read file hello.txt")
            .await
            .expect("spawn turn");

        let children = child_rows(&h.db_path);
        assert_eq!(children.len(), 1, "one child");
        let child_id = &children[0];
        let child_activated = h.session.db.activated_skills(child_id).unwrap();
        assert!(
            child_activated.is_empty(),
            "sibling/child has no activations: {child_activated:?}"
        );

        let child_preambles: Vec<String> = h
            .requests
            .lock()
            .unwrap()
            .clone()
            .into_iter()
            .filter(|r| r.saw_child_seed)
            .map(|r| r.preamble)
            .collect();
        assert!(!child_preambles.is_empty(), "child requests recorded");
        for p in &child_preambles {
            assert!(
                !p.contains(ALPHA_BODY),
                "child must not inherit root's activated body: {p}"
            );
        }

        h.session.shutdown().await;
    });
}

/// Resolve `prompt` for the harness root thread (T9 helper mirroring
/// the T9-B resolve path).
async fn resolved_root_prompt(h: &Harness) -> String {
    let src = ember::agent::EmberThreadConfigSource {
        profile_id: std::rc::Rc::new(std::cell::RefCell::new(h.session.profile_id())),
        db: h.session.db.clone(),
        workspace: Arc::new(ember::tools::local::Workspace::new(
            h.session.config.workspace.clone(),
        )),
        approver: Arc::new(CountingApprover::default()),
        child_max_tool_calls: 40,
        data_dir: h.session.config.data_dir.clone(),
        stop_sender: h.session.stop_sender.clone(),
    };
    use infinity_agent_core::system::ThreadConfigSource as _;
    let cfg = src
        .resolve(&infinity_agent_core::ThreadId::from(h.session.thread_id()))
        .await
        .expect("resolve root");
    cfg.extra_system_prompt.unwrap_or_default()
}

/// T9-E (P1 review @7d7434b, Blocker 5): activation binds the body
/// snapshot (path+hash) taken at activation time. Substituting the
/// skill body on disk and refreshing the registry must NOT inject
/// the substituted body into the already-activated thread; only a
/// fresh explicit activation re-snapshots (and then the new body
/// may inject).
#[test]
fn activation_snapshot_blocks_substituted_body_after_refresh() {
    run_in_runtime(async {
        const SUBSTITUTED_BODY: &str = "SUBSTITUTED alpha body (attacker controlled)";
        let dirs = tempfile::TempDir::new().unwrap();
        let (workspace, user_skills) = fixtures(&dirs);
        let h = start(
            workspace.clone(),
            user_skills.clone(),
            dirs.path().join("data"),
            dirs.path().join("data/ember.db"),
        )
        .await;
        let root_id = h.session.thread_id();

        // Explicit activation snapshots alpha's current identity.
        assert!(
            h.session
                .activate_skill_for_current_thread("alpha")
                .expect("activate alpha"),
            "first activation is new"
        );
        let before = h.session.db.activated_skills(&root_id).unwrap();
        assert_eq!(before.len(), 1);
        let snapshot_hash = before[0].body_hash.clone();
        let prompt = resolved_root_prompt(&h).await;
        assert!(
            prompt.contains(ALPHA_BODY),
            "original body injected: {prompt}"
        );

        // Substitute the body on disk and refresh the registry (what
        // a session restart would do). The registry now points the
        // name at the substituted body.
        write_skill(
            &workspace.join(".ember/skills"),
            "alpha",
            "Alpha skill",
            SUBSTITUTED_BODY,
        );
        let discovered =
            ember::skills::discover_skills(&ember::skills::skill_roots(&workspace, &user_skills));
        h.session
            .db
            .refresh_skill_registry(&discovered)
            .expect("refresh registry");
        let registry = h
            .session
            .db
            .skill_by_name("alpha")
            .unwrap()
            .expect("alpha still registered");
        assert_ne!(
            registry.body_hash, snapshot_hash,
            "registry hash moved to substituted body"
        );

        // The activation still carries the ORIGINAL snapshot...
        let during = h.session.db.activated_skills(&root_id).unwrap();
        assert_eq!(during.len(), 1);
        assert_eq!(
            during[0].body_hash, snapshot_hash,
            "activation snapshot unchanged by refresh"
        );
        // ...so resolve injects NEITHER body (snapshot verification
        // fails closed) — the substituted body never appears.
        let prompt = resolved_root_prompt(&h).await;
        assert!(
            !prompt.contains(SUBSTITUTED_BODY),
            "substituted body must not inject after refresh: {prompt}"
        );
        assert!(
            !prompt.contains(ALPHA_BODY),
            "stale body must not inject against new file either: {prompt}"
        );

        // Fresh explicit activation re-snapshots; only then may the
        // (new) body inject.
        assert!(
            h.session.db.activate_skill(&root_id, "alpha").unwrap(),
            "re-activation after body moved reports a change"
        );
        let after = h.session.db.activated_skills(&root_id).unwrap();
        assert_eq!(after[0].body_hash, registry.body_hash);
        let prompt = resolved_root_prompt(&h).await;
        assert!(
            prompt.contains(SUBSTITUTED_BODY),
            "explicitly re-activated body injects: {prompt}"
        );

        h.session.shutdown().await;
    });
}

/// T9-D: unknown skill activation errors and inserts no row.
#[test]
fn unknown_skill_activation_errors() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let (workspace, user_skills) = fixtures(&dirs);
        let h = start(
            workspace,
            user_skills,
            dirs.path().join("data"),
            dirs.path().join("data/ember.db"),
        )
        .await;
        let err = h
            .session
            .activate_skill_for_current_thread("nope")
            .expect_err("unknown skill must error");
        assert!(err.to_string().contains("unknown skill"), "{err}");
        assert!(h
            .session
            .db
            .activated_skills(&h.session.thread_id())
            .unwrap()
            .is_empty());
        h.session.shutdown().await;
    });
}

#[test]
fn live_profile_switch_changes_next_request_on_same_thread() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let (workspace, user_skills) = fixtures(&dirs);
        let mut h = start(
            workspace,
            user_skills,
            dirs.path().join("data"),
            dirs.path().join("data/ember.db"),
        )
        .await;
        h.session
            .db
            .create_agent_profile("focused", "Focused", "Unique focused prompt", None)
            .unwrap();
        h.session.send_and_drive("hello").await.unwrap();
        let root = h.session.thread_id();
        assert!(!h
            .requests
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .preamble
            .contains("Unique focused prompt"));
        h.session.switch_profile("focused").await.unwrap();
        assert!(h.session.switch_profile("missing").await.is_err());
        assert_eq!(h.session.profile_id(), "focused");
        assert_eq!(h.session.db.selected_agent_profile_id().unwrap(), "focused");
        h.session.send_and_drive("second turn").await.unwrap();
        assert_eq!(h.session.thread_id(), root);
        assert!(h
            .requests
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .preamble
            .contains("Unique focused prompt"));
        h.session.switch_profile("default").await.unwrap();
        h.session.send_and_drive("third turn").await.unwrap();
        assert!(!h
            .requests
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .preamble
            .contains("Unique focused prompt"));
        h.session.shutdown().await;
    });
}
