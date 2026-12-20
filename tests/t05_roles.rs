//! T05 storage guarantees for pinned role versions and competing editors.

use ember::store::{AgentRoleRecord, Db};
use rusqlite::Connection;

fn role(name: &str) -> AgentRoleRecord {
    AgentRoleRecord {
        role: name.into(),
        version: 1,
        status: "active".into(),
        description: format!("Role {name}"),
        system_prompt: format!("Act as {name}"),
        model: "model-v1".into(),
        fallback_model: Some("backup".into()),
        subagent_model: Some("small".into()),
        tools_json: r#"["read"]"#.into(),
        permissions_json: r#"{"git_push":false}"#.into(),
        budgets_json: r#"{"rounds":3}"#.into(),
        skills_json: r#"["docs"]"#.into(),
        evolve: false,
        created_at: 0,
    }
}

#[test]
fn pinned_role_survives_edit_and_reopen_without_affecting_another_role() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("roles.db");
    let db = Db::open(&path).unwrap();
    let original = db.create_agent_role(&role("writer")).unwrap();
    let other = db.create_agent_role(&role("reader")).unwrap();
    assert!(db.create_agent_role(&original).is_err());
    let mut edit = original.clone();
    edit.system_prompt = "Revised instructions".into();
    edit.model = "model-v2".into();
    edit.fallback_model = None;
    edit.evolve = true;
    let updated = db.edit_agent_role(&edit).unwrap();
    assert_eq!(updated.version, 2);
    drop(db);

    let db = Db::open(&path).unwrap();
    let mut archived = original;
    archived.status = "archived".into();
    assert_eq!(db.get_agent_role("writer", 1).unwrap(), Some(archived));
    assert_eq!(db.active_agent_role("reader").unwrap(), Some(other));
    assert_eq!(db.active_agent_role("writer").unwrap(), Some(updated));
    let latest = db.get_agent_role("writer", 2).unwrap().unwrap();
    assert_eq!(latest.status, "active");
    assert_eq!(latest.system_prompt, "Revised instructions");
    assert_eq!(latest.model, "model-v2");
    assert_eq!(latest.fallback_model, None);
    assert!(latest.evolve);
    assert!(db.get_agent_role("reader", 2).unwrap().is_none());
    assert!(db.active_agent_role("missing").unwrap().is_none());
}

#[test]
fn stale_editor_on_another_connection_cannot_overwrite_the_winner() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("roles.db");
    let first = Db::open(&path).unwrap();
    let second = Db::open(&path).unwrap();
    let mut winner = first.create_agent_role(&role("writer")).unwrap();
    let mut stale = second.active_agent_role("writer").unwrap().unwrap();
    winner.system_prompt = "Winning edit".into();
    stale.system_prompt = "Outdated edit".into();
    let current = first.edit_agent_role(&winner).unwrap();
    assert!(second.edit_agent_role(&stale).is_err());
    assert_eq!(second.active_agent_role("writer").unwrap(), Some(current));
    assert!(first.get_agent_role("writer", 3).unwrap().is_none());
}

#[test]
fn rejected_insert_rolls_back_archival_and_preserves_the_version_number() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("roles.db");
    let db = Db::open(&path).unwrap();
    let original = db.create_agent_role(&role("writer")).unwrap();
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_edit BEFORE INSERT ON agent_roles
         WHEN NEW.role = 'writer' AND NEW.version = 2
         BEGIN SELECT RAISE(ABORT, 'forced insert failure'); END;",
    )
    .unwrap();
    let mut edit = original.clone();
    edit.model = "model-v2".into();
    assert!(db.edit_agent_role(&edit).is_err());
    assert_eq!(db.active_agent_role("writer").unwrap(), Some(original));
    assert!(db.get_agent_role("writer", 2).unwrap().is_none());
    conn.execute_batch("DROP TRIGGER reject_edit;").unwrap();
    assert_eq!(db.edit_agent_role(&edit).unwrap().version, 2);
}

#[test]
fn malformed_or_wrong_shape_policies_cannot_replace_active_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("roles.db")).unwrap();
    let original = db.create_agent_role(&role("reader")).unwrap();
    for invalid in ["{", "[]", "null", "true"] {
        let mut edit = original.clone();
        edit.permissions_json = invalid.into();
        assert!(db.edit_agent_role(&edit).is_err(), "{invalid}");
    }
    assert_eq!(db.active_agent_role("reader").unwrap(), Some(original));
    assert!(db.get_agent_role("reader", 2).unwrap().is_none());
}
