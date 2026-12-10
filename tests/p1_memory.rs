//! P1 slice-5 scoped-memory exit tests (T8), in-process through a real
//! `Session` with the deterministic scripted provider.
//!
//! Evidence: a fresh child excludes parent memory; an inherit child sees
//! parent memory up to the spawn point; deletion empties recall while the
//! parent's spawn-call resolution still works.

use ember::agent::Session;
use ember::approver::{Approver, Decision};
use ember::config::{AppConfig, BudgetConfig, Settings};
use ember::provider::RecordedRequest;
use ember::store::SqliteConversationStore;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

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

struct Harness {
    db_path: PathBuf,
    session: Session,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
}

async fn start_harness(dirs: &tempfile::TempDir) -> Harness {
    let workspace = dirs.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("hello.txt"), "hello from workspace\n").unwrap();
    let data_dir = dirs.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let db_path = data_dir.join("ember.db");
    let approver = Arc::new(CountingApprover::default());
    let config = AppConfig {
        data_dir,
        db_path: db_path.clone(),
        workspace,
        user_skills_dir: dirs.path().join("user-skills"),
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
        db_path,
        session,
        requests,
    }
}

fn child_rows(db_path: &PathBuf) -> Vec<(String, i64, i64)> {
    let conn = rusqlite::Connection::open(db_path).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT thread_id, closed, fresh_context FROM threads \
             WHERE parent_thread_id IS NOT NULL ORDER BY rowid",
        )
        .unwrap();
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })
        .unwrap();
    rows.map(|r| r.unwrap()).collect()
}

fn recorded(h: &Harness) -> Vec<RecordedRequest> {
    h.requests.lock().unwrap().clone()
}

fn child_preambles(h: &Harness) -> Vec<String> {
    recorded(h)
        .into_iter()
        .filter(|r| r.saw_child_seed)
        .map(|r| r.preamble)
        .collect()
}

/// T8-A: a fresh child recalls no parent memory (fresh severs ancestors).
#[test]
fn fresh_child_recall_excludes_parent_memory() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let mut h = start_harness(&dirs).await;

        h.session
            .send_and_drive("remember alpha=1")
            .await
            .expect("remember turn");
        h.session
            .send_and_drive("spawn worker read file hello.txt")
            .await
            .expect("spawn turn");

        let children = child_rows(&h.db_path);
        assert_eq!(children.len(), 1, "one child");
        assert_eq!(children[0].2, 1, "fresh context child");
        let preambles = child_preambles(&h);
        assert!(!preambles.is_empty(), "child requests recorded");
        for p in &preambles {
            assert!(
                !p.contains("[scoped memory]"),
                "fresh child must not recall parent memory: {p}"
            );
            assert!(!p.contains("alpha"), "fresh child must not see alpha: {p}");
        }
        // The parent's own memory row exists but is scoped to the root.
        let rows = h.session.db.recall_memory(&h.session.thread_id()).unwrap();
        assert_eq!(rows.len(), 1, "root has its own memory row");
        assert_eq!(rows[0].key, "alpha");

        h.session.shutdown().await;
    });
}

/// T8-B: an inherit-context child sees parent memory up to the spawn point.
#[test]
fn inherit_child_recall_includes_parent_memory() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let mut h = start_harness(&dirs).await;

        h.session
            .send_and_drive("remember alpha=1")
            .await
            .expect("remember turn");
        h.session
            .send_and_drive("spawn inherit worker read file hello.txt")
            .await
            .expect("spawn inherit turn");

        let children = child_rows(&h.db_path);
        assert_eq!(children.len(), 1, "one child");
        assert_eq!(children[0].2, 0, "inherit child not fresh");
        let preambles = child_preambles(&h);
        assert!(
            preambles.iter().any(|p| p.contains("[scoped memory]")),
            "inherit child recalls parent memory: {preambles:?}"
        );
        assert!(
            preambles.iter().any(|p| p.contains("alpha: 1")),
            "inherit child sees the parent key/value: {preambles:?}"
        );

        h.session.shutdown().await;
    });
}

/// T8-C: deletion (tombstone) empties recall while the parent's spawn-call
/// resolution still works and the parent's own history is untouched.
#[test]
fn deletion_empties_recall_and_preserves_parent_spawn_resolution() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let mut h = start_harness(&dirs).await;

        h.session
            .send_and_drive("spawn worker read file hello.txt")
            .await
            .expect("spawn turn");
        let children = child_rows(&h.db_path);
        assert_eq!(children.len(), 1);
        let child_id = children[0].0.clone();

        // Parent can resolve its spawn call before deletion.
        let store = SqliteConversationStore::new(h.session.db.clone());
        let before = {
            use infinity_agent_core::traits::ConversationStore as _;
            store
                .get_thread_parent_info(&infinity_agent_core::ThreadId::from(child_id.clone()))
                .await
                .expect("parent info")
        };
        assert!(before.is_some(), "spawn resolution works before delete");

        assert!(
            h.session.purge_thread_scope(&child_id).expect("purge"),
            "purge succeeds"
        );
        assert!(h.session.db.is_thread_deleted(&child_id).unwrap());

        // Recall for the tombstoned child is empty.
        let rows = h.session.db.recall_memory(&child_id).unwrap();
        assert!(rows.is_empty(), "tombstoned thread recalls nothing");

        // Parent spawn resolution still works (threads row retained).
        let after = {
            use infinity_agent_core::traits::ConversationStore as _;
            store
                .get_thread_parent_info(&infinity_agent_core::ThreadId::from(child_id.clone()))
                .await
                .expect("parent info after")
        };
        assert!(after.is_some(), "spawn resolution survives the tombstone");
        assert_eq!(after, before, "same (parent, spawn_call) pair");
        // The child row is still present (closed + deleted), and the
        // parent's own thread row is untouched.
        assert_eq!(child_rows(&h.db_path).len(), 1, "child row retained");
        assert!(!h
            .session
            .db
            .is_thread_deleted(&h.session.thread_id())
            .unwrap());

        h.session.shutdown().await;
    });
}

/// T8-D: memory recall is tombstone-gated — a deleted thread recalls
/// nothing even if a later write targets the same scope, and re-writing
/// a live key updates its value.
#[test]
fn deleted_thread_memory_cannot_be_resurrected() {
    run_in_runtime(async {
        let dir = tempfile::tempdir().unwrap();
        let db = ember::store::Db::open(&dir.path().join("t.db")).unwrap();
        let store = SqliteConversationStore::new(db.clone());
        {
            use infinity_agent_core::traits::ConversationStore as _;
            store
                .ensure_root_thread(&infinity_agent_core::ThreadId::from("root"))
                .await
                .unwrap();
        }
        db.upsert_memory("root", "root", "k", "v1").unwrap();
        assert_eq!(db.recall_memory("root").unwrap().len(), 1);
        // Re-writing a live key updates its value.
        db.upsert_memory("root", "root", "k", "v2").unwrap();
        let rows = db.recall_memory("root").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].value, "v2");
        // After deletion the scope recalls nothing, and a later write to
        // the same scope cannot resurrect it (thread tombstone gates).
        db.purge_thread_scope("root").unwrap();
        assert!(db.recall_memory("root").unwrap().is_empty());
        db.upsert_memory("root", "root", "k", "v3").unwrap();
        assert!(db.recall_memory("root").unwrap().is_empty());
    });
}

/// T8-E (P1 review @7d7434b, Blocker 3): a post-spawn update to the
/// parent must not leak into an already-spawned inherit child's
/// recall — the child keeps the value as of its spawn point, while
/// the parent (and children spawned after the update) see the new
/// value. Append-only writes give the update a fresh id above the
/// child's recorded cutoff.
#[test]
fn post_spawn_update_not_visible_to_inherit_child() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let mut h = start_harness(&dirs).await;
        let root_id = h.session.thread_id();

        h.session
            .send_and_drive("remember alpha=1")
            .await
            .expect("remember turn");
        h.session
            .send_and_drive("spawn inherit worker read file hello.txt")
            .await
            .expect("spawn inherit turn");
        let children = child_rows(&h.db_path);
        assert_eq!(children.len(), 1, "one child");
        let child_id = children[0].0.clone();

        // Parent updates the key AFTER the spawn.
        let id_v1 = h.session.db.recall_memory(&root_id).unwrap()[0].id;
        let id_v2 = h
            .session
            .db
            .upsert_memory(&root_id, &root_id, "alpha", "2")
            .unwrap();
        assert!(id_v2 > id_v1, "append-only update gets a fresh id");

        // Child recall: still the spawn-point value.
        let child_rows_now = h.session.db.recall_memory(&child_id).unwrap();
        let alpha = child_rows_now.iter().find(|r| r.key == "alpha");
        assert_eq!(
            alpha.map(|r| r.value.as_str()),
            Some("1"),
            "inherit child must not see post-spawn update: {child_rows_now:?}"
        );
        // Parent recall: the new value (newest row wins).
        let root_rows = h.session.db.recall_memory(&root_id).unwrap();
        assert_eq!(root_rows.len(), 1, "one live row per key for parent");
        assert_eq!(root_rows[0].value, "2");

        // (A later spawn would now see "2": the parent's own recall
        // above proves the newest row; the scripted provider spawns
        // only once per root history, so no second child is driven.)
        let _ = &h;

        h.session.shutdown().await;
    });
}

/// T8-F (P1 review @7d7434b, Blocker 3): delete-then-update cannot
/// resurrect. After the parent scope is purged (tombstoned), a later
/// write to the same key gets a fresh id above the spawned child's
/// cutoff and the tombstone gate keeps both recalls empty/clean: the
/// inherit child sees neither the deleted row nor the resurrecting
/// write.
#[test]
fn delete_then_update_does_not_resurrect_for_child() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let mut h = start_harness(&dirs).await;
        let root_id = h.session.thread_id();

        h.session
            .send_and_drive("remember alpha=1")
            .await
            .expect("remember turn");
        h.session
            .send_and_drive("spawn inherit worker read file hello.txt")
            .await
            .expect("spawn inherit turn");
        let children = child_rows(&h.db_path);
        assert_eq!(children.len(), 1, "one child");
        let child_id = children[0].0.clone();
        // Positive control: child recalls alpha=1 before delete/update.
        let id_v1 = h.session.db.recall_memory(&child_id).unwrap()[0].id;
        assert_eq!(
            h.session.db.recall_memory(&child_id).unwrap()[0].value,
            "1",
            "positive control: inherit child sees alpha=1 pre-delete"
        );

        // Delete the parent scope, then write the same key again.
        assert!(h.session.db.purge_thread_scope(&root_id).unwrap());
        let id_v3 = h
            .session
            .db
            .upsert_memory(&root_id, &root_id, "alpha", "3")
            .unwrap();
        assert!(id_v3 > id_v1, "rewrite gets a fresh append-only id");

        // Root recalls nothing (its own tombstone gates).
        assert!(
            h.session.db.recall_memory(&root_id).unwrap().is_empty(),
            "tombstoned root recalls nothing after rewrite"
        );
        // The pre-spawn inherit child: the v1 row is tombstone-deleted
        // and the v3 row is above its cutoff — no alpha at all.
        let child_rows_now = h.session.db.recall_memory(&child_id).unwrap();
        assert!(
            child_rows_now.iter().all(|r| r.key != "alpha"),
            "deleted-then-rewritten key must not resurrect for child: {child_rows_now:?}"
        );

        h.session.shutdown().await;
    });
}

/// T8 migration (P1 review @7d7434b, Blocker 3): a pre-repair DB whose
/// `memory` table still carries the old `UNIQUE(scope,key)` constraint
/// is rebuilt on open — ids and soft-deletes preserved, the unique
/// constraint gone, and repeat-key writes (append-only) succeed with
/// ids continuing past the old rows.
#[test]
fn old_schema_memory_migrates_to_append_only() {
    run_in_runtime(async {
        let dirs = tempfile::TempDir::new().unwrap();
        let mut h = start_harness(&dirs).await;
        let root_id = h.session.thread_id();
        h.session
            .send_and_drive("remember alpha=1")
            .await
            .expect("remember turn");
        let id_v1 = h.session.db.recall_memory(&root_id).unwrap()[0].id;
        h.session.shutdown().await;

        // Rebuild `memory` in the pre-repair shape (UNIQUE + a
        // soft-deleted row), exactly as a 7d7434b-era DB would look.
        // T00 Q4: a DB from that era also has no `schema_migrations`
        // ledger (that table arrives with the migration runner), so
        // the surgery drops it too — the fixture below is then a
        // faithful unstamped legacy DB for `Db::open` to migrate.
        {
            let conn = rusqlite::Connection::open(&h.db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE memory_old (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    root_thread_id TEXT NOT NULL,
                    scope_thread_id TEXT NOT NULL,
                    key TEXT NOT NULL,
                    value TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    deleted_at INTEGER,
                    UNIQUE (scope_thread_id, key)
                 );
                 INSERT INTO memory_old SELECT * FROM memory;",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO memory_old (root_thread_id, scope_thread_id, key, value, created_at, deleted_at) VALUES (?1, ?1, 'beta', 'gone', 1, 123)",
                rusqlite::params![root_id],
            )
            .unwrap();
            conn.execute_batch(
                "DROP TABLE memory; ALTER TABLE memory_old RENAME TO memory;\
                 DROP TABLE IF EXISTS schema_migrations;",
            )
            .unwrap();
        }

        // Reopen the DB directly (Db::open migrates the table); the
        // old root thread row still exists, so recall resolves as-is.
        let db = ember::store::Db::open(&h.db_path).unwrap();
        let rows = db.recall_memory(&root_id).unwrap();
        assert_eq!(rows.len(), 1, "soft-deleted beta stays deleted: {rows:?}");
        assert_eq!(rows[0].key, "alpha");
        assert_eq!(rows[0].value, "1");
        assert_eq!(rows[0].id, id_v1, "pre-migration id preserved");

        // Append-only repeat write now works (old UNIQUE would error)
        // and continues the id sequence past the preserved rows.
        let id_v2 = db.upsert_memory(&root_id, &root_id, "alpha", "2").unwrap();
        assert!(id_v2 > id_v1, "post-migration id continues sequence");
        let rows = db.recall_memory(&root_id).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].value, "2", "newest row wins for the parent");
    });
}
