//! Persisted system prompt text for agent profiles.

use super::{Db, SqliteStoreError};
use rusqlite::{params, Connection, OptionalExtension};

pub const DEFAULT_AGENT_PROFILE_ID: &str = "default";

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentProfile {
    pub profile_id: String,
    pub name: String,
    pub system_prompt: String,
    pub worker_preamble: String,
}

impl AgentProfile {
    /// Length prefixes distinguish fields even when their contents overlap.
    pub fn revision(&self) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        for value in [
            &self.profile_id,
            &self.name,
            &self.system_prompt,
            &self.worker_preamble,
        ] {
            hash.update((value.len() as u64).to_le_bytes());
            hash.update(value.as_bytes());
        }
        hash.finalize().into()
    }
}

impl Db {
    /// Bound the response before loading a legacy row into the editor.
    pub(crate) fn editor_profile(&self, id: &str) -> Result<AgentProfile, SqliteStoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let profile = Self::read_editor_profile(&tx, id)?;
        tx.commit()?;
        Ok(profile)
    }

    fn read_editor_profile(tx: &Connection, id: &str) -> Result<AgentProfile, SqliteStoreError> {
        let bytes: i64 = tx
            .query_row(
                "SELECT length(CAST(name AS BLOB)) + length(CAST(system_prompt AS BLOB))
                  + length(CAST(worker_preamble AS BLOB))
             FROM agent_profiles WHERE profile_id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(SqliteStoreError::AgentProfileUnavailable)?;
        if bytes > 256 * 1024 {
            return Err(SqliteStoreError::ResponseTooLarge);
        }
        agent_profile_on_connection(tx, id)
    }

    pub(crate) fn save_editor_profile(
        &self,
        p: &AgentProfile,
        revision: &[u8; 32],
    ) -> Result<(), SqliteStoreError> {
        let mut conn = self.lock()?;
        // Reserve the writer before comparing so another process cannot
        // change the row between the revision check and the update.
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if Self::read_editor_profile(&tx, &p.profile_id)?.revision() != *revision {
            return Err(SqliteStoreError::ProfileConflict);
        }
        Self::update_profile(
            &tx,
            &p.profile_id,
            Some(&p.name),
            Some(&p.system_prompt),
            Some(&p.worker_preamble),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn create_agent_profile(
        &self,
        id: &str,
        name: &str,
        prompt: &str,
        worker: Option<&str>,
    ) -> Result<(), SqliteStoreError> {
        let conn = self.lock()?;
        Self::insert_profile(&conn, id, name, prompt, worker)
    }

    pub(crate) fn create_picker_profile(
        &self,
        id: &str,
        name: &str,
        prompt: &str,
        worker: Option<&str>,
    ) -> Result<(), SqliteStoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        Self::insert_profile(&tx, id, name, prompt, worker)?;
        // Roll back if the new profile would make the picker inaccessible.
        Self::picker_ids(&tx)?;
        tx.commit()?;
        Ok(())
    }

    fn insert_profile(
        conn: &Connection,
        id: &str,
        name: &str,
        prompt: &str,
        worker: Option<&str>,
    ) -> Result<(), SqliteStoreError> {
        let changed = conn.execute(
            "INSERT INTO agent_profiles (profile_id, name, system_prompt, worker_preamble)
             SELECT ?1, ?2, ?3, coalesce(?4, (SELECT worker_preamble FROM agent_profiles WHERE profile_id=?5))
             WHERE ?4 IS NOT NULL OR EXISTS (SELECT 1 FROM agent_profiles WHERE profile_id=?5)
             ON CONFLICT(profile_id) DO NOTHING",
            params![id, name, prompt, worker, DEFAULT_AGENT_PROFILE_ID],
        )?;
        if changed == 0 {
            return Err(SqliteStoreError::ProfileCreationFailed);
        }
        Ok(())
    }

    pub fn edit_agent_profile(
        &self,
        id: &str,
        name: Option<&str>,
        prompt: Option<&str>,
        worker: Option<&str>,
    ) -> Result<(), SqliteStoreError> {
        let conn = self.lock()?;
        Self::update_profile(&conn, id, name, prompt, worker)
    }

    fn update_profile(
        conn: &Connection,
        id: &str,
        name: Option<&str>,
        prompt: Option<&str>,
        worker: Option<&str>,
    ) -> Result<(), SqliteStoreError> {
        let changed = conn.execute(
            "UPDATE agent_profiles SET name=coalesce(?2, name),
             system_prompt=coalesce(?3, system_prompt),
             worker_preamble=coalesce(?4, worker_preamble) WHERE profile_id=?1",
            params![id, name, prompt, worker],
        )?;
        if changed == 0 {
            return Err(SqliteStoreError::AgentProfileUnavailable);
        }
        Ok(())
    }

    /// The persisted selection for the next agent session.
    pub fn selected_agent_profile_id(&self) -> Result<String, SqliteStoreError> {
        let conn = self.lock()?;
        conn.query_row(
            "SELECT p.profile_id FROM agent_profile_selection s
             JOIN agent_profiles p ON p.profile_id=s.profile_id WHERE s.singleton=1",
            [],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(SqliteStoreError::AgentProfileUnavailable)
    }

    /// Bound picker rows before materializing IDs or sending them over the socket.
    pub fn profile_picker_ids(&self) -> Result<Vec<String>, SqliteStoreError> {
        let conn = self.lock()?;
        Self::picker_ids(&conn)
    }

    fn picker_ids(conn: &Connection) -> Result<Vec<String>, SqliteStoreError> {
        let mut stmt = conn.prepare(
            "SELECT CASE WHEN length(CAST(profile_id AS BLOB)) <= 4096 THEN profile_id END
             FROM agent_profiles ORDER BY profile_id LIMIT 1025",
        )?;
        let mut ids = Vec::new();
        let mut remaining = 1024 * 1024usize;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if ids.len() == 1024 {
                return Err(SqliteStoreError::ResponseTooLarge);
            }
            let id = row
                .get::<_, Option<String>>(0)?
                .ok_or(SqliteStoreError::ResponseTooLarge)?;
            remaining = remaining
                .checked_sub(id.len())
                .ok_or(SqliteStoreError::ResponseTooLarge)?;
            ids.push(id);
        }
        Ok(ids)
    }

    /// List profile IDs and mark the one selected for the next session.
    pub fn list_agent_profiles(&self) -> Result<Vec<(String, bool)>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT p.profile_id, s.profile_id IS NOT NULL FROM agent_profiles p
             LEFT JOIN agent_profile_selection s ON s.singleton=1 AND s.profile_id=p.profile_id
             ORDER BY p.profile_id",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<Result<_, _>>().map_err(Into::into)
    }

    /// Validate and save the new selection in one SQLite statement.
    pub fn select_agent_profile(&self, profile_id: &str) -> Result<(), SqliteStoreError> {
        let changed = self.lock()?.execute(
            "INSERT INTO agent_profile_selection (singleton, profile_id)
             SELECT 1, profile_id FROM agent_profiles WHERE profile_id=?1
             ON CONFLICT(singleton) DO UPDATE SET profile_id=excluded.profile_id",
            [profile_id],
        )?;
        if changed == 0 {
            return Err(SqliteStoreError::AgentProfileUnavailable);
        }
        Ok(())
    }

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
    fn picker_creation_rolls_back_when_the_list_is_full() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("profiles.db")).unwrap();
        db.lock()
            .unwrap()
            .execute_batch(
                "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<1023)
             INSERT INTO agent_profiles (profile_id,name,system_prompt,worker_preamble)
             SELECT printf('p%d',n),'Name','Root','Worker' FROM ids;",
            )
            .unwrap();
        assert!(matches!(
            db.create_picker_profile("overflow", "Overflow", "Root", None),
            Err(SqliteStoreError::ResponseTooLarge)
        ));
        assert_eq!(db.profile_picker_ids().unwrap().len(), 1024);
        assert!(matches!(
            db.agent_profile("overflow"),
            Err(SqliteStoreError::AgentProfileUnavailable)
        ));
    }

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
