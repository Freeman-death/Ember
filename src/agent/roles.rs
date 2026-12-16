//! Initial role definitions. Importing a role does not grant any tools.

use crate::store::roles::insert_role;
use crate::store::{
    agent_profile_on_connection, AgentRoleRecord, SqliteStoreError, DEFAULT_AGENT_PROFILE_ID,
};
use rusqlite::{Connection, TransactionBehavior};

/// Only legacy scopes without a role inherit main. Explicit names must
/// still be resolved by the caller, including unknown or invalid names.
pub fn role_for_scope(role: Option<&str>) -> &str {
    role.unwrap_or("main")
}

type Seed = (&'static str, &'static str, Option<&'static str>);

const SEEDS: [Seed; 6] = [
    ("main", "Owner conversation", None),
    (
        "architect",
        "Planning and task breakdown",
        Some(include_str!("../../assets/roles/architect.md")),
    ),
    (
        "engineer",
        "Implementation",
        Some(include_str!("../../assets/roles/engineer.md")),
    ),
    (
        "qa",
        "Independent testing",
        Some(include_str!("../../assets/roles/qa.md")),
    ),
    (
        "reviewer",
        "Independent review",
        Some(include_str!("../../assets/roles/reviewer.md")),
    ),
    (
        "devops",
        "Operations",
        Some(include_str!("../../assets/roles/devops.md")),
    ),
];

/// One indexed existence check per name, even for roles with a long
/// version history. An archived role must never be silently reactivated.
fn missing_roles(conn: &Connection) -> Result<Vec<Seed>, SqliteStoreError> {
    let sql = "SELECT EXISTS(SELECT 1 FROM agent_roles WHERE role = ?1)";
    let mut query = conn.prepare_cached(sql)?;
    let mut missing = Vec::new();
    for seed in SEEDS {
        let exists: bool = query.query_row([seed.0], |row| row.get(0))?;
        if !exists {
            missing.push(seed);
        }
    }
    Ok(missing)
}

pub(crate) fn seed_roles(conn: &mut Connection) -> Result<(), SqliteStoreError> {
    if missing_roles(conn)?.is_empty() {
        return Ok(());
    }
    // Another opener may finish seeding before we acquire the write lock.
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for (role, description, prompt) in missing_roles(&tx)? {
        let system_prompt = match prompt {
            Some(text) => text.to_owned(),
            None => agent_profile_on_connection(&tx, DEFAULT_AGENT_PROFILE_ID)?.system_prompt,
        };
        if system_prompt.trim().is_empty() {
            return Err(SqliteStoreError::AgentProfileUnavailable);
        }
        let record = AgentRoleRecord {
            role: role.to_owned(),
            version: 1,
            status: "active".into(),
            description: description.to_owned(),
            system_prompt,
            model: String::new(),
            fallback_model: None,
            subagent_model: None,
            tools_json: "[]".into(),
            permissions_json: "{}".into(),
            budgets_json: "{}".into(),
            skills_json: "[]".into(),
            evolve: false,
            created_at: 0,
        };
        insert_role(&tx, &record, 1)?;
    }
    tx.commit()?;
    Ok(())
}
