//! Skill registry/activations (moved verbatim from store.rs, T00 Q5).

use super::errors::err;
use super::{now_unix, Db, SkillRecord, SqliteStoreError};
use rusqlite::{params, OptionalExtension};

impl Db {
    /// Replace the registry with the discovered set (frontmatter only;
    /// bodies are never stored). Skills that disappeared from disk
    /// leave the catalogue; dangling activations resolve from their
    /// activation snapshot (path+hash) and fail body verification if
    /// the file is gone. Returns the number of registered skills.
    pub fn refresh_skill_registry(
        &self,
        skills: &[crate::skills::DiscoveredSkill],
    ) -> Result<usize, SqliteStoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction().map_err(err)?;
        tx.execute("DELETE FROM skills", []).map_err(err)?;
        for s in skills {
            tx.execute(
                "INSERT OR REPLACE INTO skills (name, path, description, body_hash) VALUES (?1,?2,?3,?4)",
                params![
                    s.name,
                    s.path.to_string_lossy().to_string(),
                    s.description,
                    s.body_hash
                ],
            )
            .map_err(err)?;
        }
        tx.commit().map_err(err)?;
        Ok(skills.len())
    }

    pub fn list_skills(&self) -> Result<Vec<SkillRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare("SELECT name, path, description, body_hash FROM skills ORDER BY name ASC")
            .map_err(err)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(SkillRecord {
                    name: r.get(0)?,
                    path: r.get(1)?,
                    description: r.get(2)?,
                    body_hash: r.get(3)?,
                })
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
    }

    pub fn skill_by_name(&self, name: &str) -> Result<Option<SkillRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let row = conn
            .query_row(
                "SELECT name, path, description, body_hash FROM skills WHERE name=?1",
                params![name],
                |r| {
                    Ok(SkillRecord {
                        name: r.get(0)?,
                        path: r.get(1)?,
                        description: r.get(2)?,
                        body_hash: r.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(err)?;
        Ok(row)
    }

    /// Record a per-thread skill activation, snapshotting the exact
    /// registry identity (path + body hash) at activation time (P1
    /// review @7d7434b): resolve verifies the body against this
    /// snapshot, so a later registry refresh that repoints the name
    /// at a substituted body cannot inject it without a fresh
    /// explicit activation. Returns true when a new activation row
    /// was inserted or the snapshot changed (re-activation after the
    /// body moved); false only for an unchanged repeat activation.
    pub fn activate_skill(
        &self,
        thread_id: &str,
        skill_name: &str,
    ) -> Result<bool, SqliteStoreError> {
        let conn = self.lock()?;
        let snapshot: Option<(String, String)> = conn
            .query_row(
                "SELECT path, body_hash FROM skills WHERE name=?1",
                params![skill_name],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(err)?;
        let Some((path, body_hash)) = snapshot else {
            return Err(err(format!("cannot activate unknown skill '{skill_name}'")));
        };
        let existing: Option<(String, String)> = conn
            .query_row(
                "SELECT path, body_hash FROM skill_activations WHERE thread_id=?1 AND skill_name=?2",
                params![thread_id, skill_name],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(err)?;
        match existing {
            None => {
                conn.execute(
                    "INSERT INTO skill_activations (thread_id, skill_name, activated_at, path, body_hash) VALUES (?1,?2,?3,?4,?5)",
                    params![thread_id, skill_name, now_unix(), path, body_hash],
                )
                .map_err(err)?;
                Ok(true)
            }
            Some((old_path, old_hash)) if old_path != path || old_hash != body_hash => {
                conn.execute(
                    "UPDATE skill_activations SET path=?3, body_hash=?4, activated_at=?5 WHERE thread_id=?1 AND skill_name=?2",
                    params![thread_id, skill_name, path, body_hash, now_unix()],
                )
                .map_err(err)?;
                Ok(true)
            }
            Some(_) => Ok(false),
        }
    }

    /// Skills activated for exactly this thread (no ancestor/global
    /// fallback — sibling isolation by construction). Identity
    /// (path/body_hash) comes from the activation snapshot, never the
    /// live registry; the description is display-only from the
    /// registry when the skill is still discovered.
    pub fn activated_skills(&self, thread_id: &str) -> Result<Vec<SkillRecord>, SqliteStoreError> {
        let conn = self.lock()?;
        let mut stmt = conn
            .prepare(
                "SELECT a.skill_name, a.path, COALESCE(s.description,''), a.body_hash FROM skill_activations a LEFT JOIN skills s ON s.name = a.skill_name WHERE a.thread_id=?1 ORDER BY a.activated_at ASC, a.skill_name ASC",
            )
            .map_err(err)?;
        let rows = stmt
            .query_map(params![thread_id], |r| {
                Ok(SkillRecord {
                    name: r.get(0)?,
                    path: r.get(1)?,
                    description: r.get(2)?,
                    body_hash: r.get(3)?,
                })
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(err)?);
        }
        Ok(out)
    }

    // ---- workflow runs (Ember-owned, P2) ----
}
