//! T05 seed import must preserve installed prompts and operator edits.

use ember::agent::roles::role_for_scope;
use ember::store::{Db, DEFAULT_AGENT_PROFILE_ID};
use rusqlite::Connection;

const ROLES: [&str; 6] = ["main", "architect", "engineer", "qa", "reviewer", "devops"];

#[test]
fn fresh_database_seeds_active_roles_and_preserves_the_default_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(&dir.path().join("ember.db")).unwrap();
    let profile = db.agent_profile(DEFAULT_AGENT_PROFILE_ID).unwrap();
    for name in ROLES {
        let seed = db.active_agent_role(name).unwrap().expect(name);
        assert_eq!(seed.role, name);
        assert_eq!(seed.version, 1);
        assert_eq!(seed.status, "active");
        assert!(!seed.system_prompt.trim().is_empty());
        if name == "main" {
            assert_eq!(seed.system_prompt, profile.system_prompt);
        }
    }
}

#[test]
fn reopening_preserves_operator_edits_and_never_reimports_versions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ember.db");
    let db = Db::open(&path).unwrap();
    let mut original = db.active_agent_role("reviewer").unwrap().unwrap();
    let mut edit = original.clone();
    edit.system_prompt = "Review the changelog before the diff.".into();
    let saved = db.edit_agent_role(&edit).unwrap();
    assert_eq!(saved.version, 2);
    original.status = "archived".into();
    drop(db);

    for _ in 0..2 {
        let reopened = Db::open(&path).unwrap();
        let pinned = reopened.get_agent_role("reviewer", 1).unwrap().unwrap();
        let active = reopened.active_agent_role("reviewer").unwrap().unwrap();
        assert_eq!(pinned, original);
        assert_eq!(active, saved);
    }

    let conn = Connection::open(&path).unwrap();
    for name in ROLES {
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM agent_roles WHERE role = ?1",
                [name],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, if name == "reviewer" { 2 } else { 1 }, "{name}");
    }
}

#[test]
fn first_import_uses_existing_custom_profile_verbatim() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ember.db");
    let mut conn = Connection::open(&path).unwrap();
    ember::migrate::run(&mut conn).unwrap();
    let prompt = "  Owner's custom prompt — preserve whitespace.\n\n";
    let changed = conn
        .execute(
            "UPDATE agent_profiles SET system_prompt = ?1 WHERE profile_id = ?2",
            [prompt, DEFAULT_AGENT_PROFILE_ID],
        )
        .unwrap();
    assert_eq!(changed, 1);
    drop(conn);

    let db = Db::open(&path).unwrap();
    let main = db.active_agent_role("main").unwrap().unwrap();
    assert_eq!(main.version, 1);
    assert_eq!(main.system_prompt, prompt);
}

#[test]
fn only_an_absent_scope_role_defaults_to_main() {
    assert_eq!(role_for_scope(None), "main");
    assert_eq!(role_for_scope(Some("qa")), "qa");
    assert_eq!(role_for_scope(Some("unknown")), "unknown");
}
