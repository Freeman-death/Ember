//! Persisted system prompt text for agent profiles.

use super::{Db, SqliteStoreError};
use rusqlite::{params, Connection, OptionalExtension};

pub const DEFAULT_AGENT_PROFILE_ID: &str = "default";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentProfile {
    pub profile_id: String,
    pub name: String,
    pub system_prompt: String,
    pub worker_preamble: String,
}

impl Db {
    /// Load prompt text for one profile. Startup resolution fails closed if
    /// the profile is absent instead of silently restoring compiled defaults.
    pub fn agent_profile(&self, profile_id: &str) -> Result<AgentProfile, SqliteStoreError> {
        let conn = self.lock()?;
        agent_profile_on_connection(&conn, profile_id)
    }
}

pub(crate) fn agent_profile_on_connection(
    conn: &Connection,
    profile_id: &str,
) -> Result<AgentProfile, SqliteStoreError> {
    conn.query_row(
        "SELECT profile_id, name, system_prompt, worker_preamble
         FROM agent_profiles WHERE profile_id=?1",
        params![profile_id],
        |row| {
            Ok(AgentProfile {
                profile_id: row.get(0)?,
                name: row.get(1)?,
                system_prompt: row.get(2)?,
                worker_preamble: row.get(3)?,
            })
        },
    )
    .optional()?
    .ok_or(SqliteStoreError::AgentProfileUnavailable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn migration_seeds_the_existing_root_and_worker_prompts_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("prompts.db")).unwrap();
        let profile = db.agent_profile(DEFAULT_AGENT_PROFILE_ID).unwrap();

        assert_eq!(profile.profile_id, DEFAULT_AGENT_PROFILE_ID);
        assert_eq!(
            profile.system_prompt,
            crate::agent::prompt::LEGACY_SYSTEM_PROMPT
        );
        assert_eq!(
            profile.worker_preamble,
            crate::agent::prompt::LEGACY_WORKER_PREAMBLE
        );
    }

    #[test]
    fn migration_rerun_preserves_existing_profile_rows() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::migrate::run(&mut conn).unwrap();
        conn.execute(
            "INSERT INTO agent_profiles (profile_id, name, system_prompt, worker_preamble)
             VALUES ('custom', 'Custom', 'custom root', 'custom worker')",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE agent_profiles
             SET system_prompt='edited default root', worker_preamble='edited default worker'
             WHERE profile_id=?1",
            [DEFAULT_AGENT_PROFILE_ID],
        )
        .unwrap();

        crate::migrate::run(&mut conn).unwrap();
        // The runner skips recorded versions. Replay the SQL itself as well.
        conn.execute_batch(include_str!("../migrations/0007_agent_profiles.sql"))
            .unwrap();

        let stored: (String, String) = conn
            .query_row(
                "SELECT system_prompt, worker_preamble FROM agent_profiles
                 WHERE profile_id='custom'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(stored, ("custom root".into(), "custom worker".into()));
        let default: (String, String) = conn
            .query_row(
                "SELECT system_prompt, worker_preamble FROM agent_profiles
                 WHERE profile_id=?1",
                [DEFAULT_AGENT_PROFILE_ID],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            default,
            ("edited default root".into(), "edited default worker".into())
        );
    }

    #[test]
    fn missing_profile_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("prompts.db")).unwrap();
        db.lock()
            .unwrap()
            .execute(
                "DELETE FROM agent_profiles WHERE profile_id=?1",
                [DEFAULT_AGENT_PROFILE_ID],
            )
            .unwrap();

        assert!(matches!(
            db.agent_profile(DEFAULT_AGENT_PROFILE_ID),
            Err(SqliteStoreError::AgentProfileUnavailable)
        ));
    }
}
