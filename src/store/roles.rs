//! Versioned role storage. Editing archives the previous revision without
//! changing its configuration, so pinned attempts can still resolve it.

use super::{now_unix, Db, SqliteStoreError};
use rusqlite::{params, Connection, OptionalExtension, Params, Row, TransactionBehavior};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentRoleRecord {
    pub role: String,
    pub version: i64,
    pub status: String,
    pub description: String,
    pub system_prompt: String,
    pub model: String,
    pub fallback_model: Option<String>,
    pub subagent_model: Option<String>,
    pub tools_json: String,
    pub permissions_json: String,
    pub budgets_json: String,
    pub skills_json: String,
    pub evolve: bool,
    pub created_at: i64,
}

fn invalid(kind: &'static str) -> SqliteStoreError {
    SqliteStoreError::Database {
        operation: "agent role",
        kind,
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && !name.chars().any(|c| c.is_whitespace() || c.is_control())
}

impl AgentRoleRecord {
    fn validate(&self) -> Result<(), SqliteStoreError> {
        if !valid_name(&self.role) || self.version <= 0 {
            return Err(invalid("invalid role identity"));
        }
        if !matches!(self.status.as_str(), "active" | "archived") {
            return Err(invalid("invalid role status"));
        }
        if self.system_prompt.trim().is_empty() {
            return Err(invalid("empty role prompt"));
        }
        // An unset role model inherits the global selection (T05 D4).
        if !self.model.is_empty() && !valid_name(&self.model) {
            return Err(invalid("invalid role model"));
        }
        for model in [&self.fallback_model, &self.subagent_model] {
            if model.as_deref().is_some_and(|name| !valid_name(name)) {
                return Err(invalid("invalid optional role model"));
            }
        }
        for list in [&self.tools_json, &self.skills_json] {
            let names: Vec<String> = serde_json::from_str(list)?;
            if !names.iter().all(|name| valid_name(name)) {
                return Err(invalid("invalid tool or skill name"));
            }
        }
        for object in [&self.permissions_json, &self.budgets_json] {
            if !serde_json::from_str::<serde_json::Value>(object)?.is_object() {
                return Err(invalid("expected role settings object"));
            }
        }
        Ok(())
    }

    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            role: row.get(0)?,
            version: row.get(1)?,
            status: row.get(2)?,
            description: row.get(3)?,
            system_prompt: row.get(4)?,
            model: row.get(5)?,
            fallback_model: row.get(6)?,
            subagent_model: row.get(7)?,
            tools_json: row.get(8)?,
            permissions_json: row.get(9)?,
            budgets_json: row.get(10)?,
            skills_json: row.get(11)?,
            evolve: row.get(12)?,
            created_at: row.get(13)?,
        })
    }
}

impl Db {
    pub fn active_role_versions(&self) -> Result<Vec<(String, i64)>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare_cached(
            "SELECT role, version FROM agent_roles WHERE status='active' ORDER BY role",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Create version one. The store owns the creation timestamp.
    pub fn create_agent_role(
        &self,
        role: &AgentRoleRecord,
    ) -> Result<AgentRoleRecord, SqliteStoreError> {
        role.validate()?;
        if role.version != 1 || role.status != "active" {
            return Err(invalid("expected active first version"));
        }
        let conn = self.lock()?;
        insert_role(&conn, role, 1)
    }

    /// Compare-and-swap against the caller's active version. Concurrent
    /// edits based on the same revision cannot overwrite one another.
    pub fn edit_agent_role(
        &self,
        role: &AgentRoleRecord,
    ) -> Result<AgentRoleRecord, SqliteStoreError> {
        role.validate()?;
        if role.status != "active" {
            return Err(invalid("expected active version"));
        }
        let next = role
            .version
            .checked_add(1)
            .ok_or_else(|| invalid("role version exhausted"))?;
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE agent_roles SET status='archived'
             WHERE role=?1 AND version=?2 AND status='active'",
            params![role.role, role.version],
        )?;
        if changed != 1 {
            return Err(invalid("missing or stale active version"));
        }
        let saved = insert_role(&tx, role, next)?;
        // The default interactive profile follows intentional main prompt
        // edits only. Model-only updates must not revert profile edits.
        if role.role == "main" {
            tx.execute(
                "UPDATE agent_profiles SET system_prompt=?1 WHERE profile_id=?2
                 AND ?1 <> (SELECT system_prompt FROM agent_roles WHERE role='main' AND version=?3)",
                params![role.system_prompt, super::DEFAULT_AGENT_PROFILE_ID, role.version],
            )?;
        }
        tx.commit()?;
        Ok(saved)
    }

    /// Resolve a pinned revision, including archived versions.
    pub fn get_agent_role(
        &self,
        role: &str,
        version: i64,
    ) -> Result<Option<AgentRoleRecord>, SqliteStoreError> {
        if !valid_name(role) || version <= 0 {
            return Err(invalid("invalid role identity"));
        }
        self.read_role("role=?1 AND version=?2", params![role, version])
    }

    /// Resolve the current version without falling back to another role.
    pub fn active_agent_role(
        &self,
        role: &str,
    ) -> Result<Option<AgentRoleRecord>, SqliteStoreError> {
        if !valid_name(role) {
            return Err(invalid("invalid role identity"));
        }
        self.read_role("role=?1 AND status='active'", [role])
    }

    fn read_role(
        &self,
        predicate: &'static str,
        bindings: impl Params,
    ) -> Result<Option<AgentRoleRecord>, SqliteStoreError> {
        let query = format!(
            "SELECT role, version, status, description, system_prompt, model,
                    fallback_model, subagent_model, tools_json, permissions_json,
                    budgets_json, skills_json, evolve, created_at
             FROM agent_roles WHERE {predicate}"
        );
        let result = self
            .lock()?
            .prepare_cached(&query)?
            .query_row(bindings, AgentRoleRecord::from_row)
            .optional()?;
        if let Some(record) = &result {
            record.validate()?;
        }
        Ok(result)
    }
}

pub(crate) fn insert_role(
    conn: &Connection,
    role: &AgentRoleRecord,
    version: i64,
) -> Result<AgentRoleRecord, SqliteStoreError> {
    let created_at = now_unix();
    conn.execute(
        "INSERT INTO agent_roles
         (role, version, status, description, system_prompt, model, fallback_model,
          subagent_model, tools_json, permissions_json, budgets_json, skills_json,
          evolve, created_at)
         VALUES (?1, ?2, 'active', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            role.role,
            version,
            role.description,
            role.system_prompt,
            role.model,
            role.fallback_model,
            role.subagent_model,
            role.tools_json,
            role.permissions_json,
            role.budgets_json,
            role.skills_json,
            role.evolve,
            created_at,
        ],
    )?;
    Ok(AgentRoleRecord {
        version,
        created_at,
        ..role.clone()
    })
}
