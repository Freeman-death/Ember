//! Bounded, consistent reads for the daemon's socket session snapshot.

use super::{
    agent_profile_on_connection, now_unix, AgentProfile, Db, MemoryRow, SkillRecord,
    SqliteStoreError, ThreadSummary, UsageTotals,
};
use infinity_agent_core::message::InfinityMessage;
use infinity_provider_protocol::message::AssistantContent;
use rusqlite::{params, Connection, OptionalExtension};

pub(crate) struct SnapshotDbSources {
    pub(crate) agent_profile: AgentProfile,
    pub(crate) sessions: Vec<ThreadSummary>,
    pub(crate) memory: Vec<MemoryRow>,
    pub(crate) skills: Vec<SkillRecord>,
    pub(crate) activations: Vec<SkillRecord>,
    pub(crate) usage_lines: Vec<String>,
    pub(crate) activated_skill_budget: usize,
    pub(crate) worker_thread: bool,
    pub(crate) history_messages: usize,
    pub(crate) history_bytes: usize,
    pub(crate) compacted_away_bytes: usize,
}

impl Db {
    /// Read and budget every persisted source from one SQLite read snapshot.
    /// The first aggregate query pins the transaction view, so later row
    /// collection cannot race a write that exceeds the checked budget.
    pub(crate) fn session_snapshot_sources(
        &self,
        thread_id: &str,
        profile_id: &str,
        budget: usize,
    ) -> Result<SnapshotDbSources, SqliteStoreError> {
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let sources = collect_snapshot_sources(&tx, thread_id, profile_id, budget, || {})?;
        tx.commit()?;
        Ok(sources)
    }
}

fn collect_snapshot_sources(
    conn: &Connection,
    thread_id: &str,
    profile_id: &str,
    budget: usize,
    after_preflight: impl FnOnce(),
) -> Result<SnapshotDbSources, SqliteStoreError> {
    let activated_skill_budget = check_snapshot_sources(conn, thread_id, profile_id, budget)?;
    after_preflight();

    let worker_thread = conn.query_row(
        "SELECT parent_thread_id IS NOT NULL FROM threads WHERE thread_id=?1",
        [thread_id],
        |row| row.get::<_, bool>(0),
    )?;
    let agent_profile = agent_profile_on_connection(conn, profile_id)?;
    let sessions = root_summaries(conn)?;
    let memory = Db::recall_memory_on_connection(conn, thread_id)?;
    let skills = skills(conn)?;
    let activations = activations(conn, thread_id)?;
    let usage_lines = usage_lines(conn, thread_id)?;
    let (history_messages, history_bytes, compacted_away_bytes) = root_history(conn, thread_id)?;

    Ok(SnapshotDbSources {
        agent_profile,
        sessions,
        memory,
        skills,
        activations,
        usage_lines,
        activated_skill_budget,
        worker_thread,
        history_messages,
        history_bytes,
        compacted_away_bytes,
    })
}

fn check_snapshot_sources(
    conn: &Connection,
    thread_id: &str,
    profile_id: &str,
    remaining: usize,
) -> Result<usize, SqliteStoreError> {
    // A source byte can expand to six escaped bytes in a JSON string. Row
    // scaffolding is charged at 512 bytes so fixed JSON fields, numbers,
    // labels, and delimiters remain covered after applying that factor.
    let mut remaining = remaining / 6;
    charge(conn, ROOT_SUMMARIES, [], &mut remaining)?;
    charge(conn, AGENT_PROFILE, [profile_id], &mut remaining)?;
    charge(conn, SCOPED_MEMORY, [thread_id], &mut remaining)?;
    charge(conn, SKILLS, [], &mut remaining)?;
    charge(conn, ACTIVATIONS, [thread_id], &mut remaining)?;
    charge(conn, CONTEXT_MESSAGES, [thread_id], &mut remaining)?;
    charge(conn, COMPACTIONS, [thread_id], &mut remaining)?;
    charge(conn, USAGE_MODELS, [], &mut remaining)?;
    Ok(remaining)
}

fn charge(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
    remaining: &mut usize,
) -> Result<(), SqliteStoreError> {
    let size = usize::try_from(conn.query_row(sql, params, |row| row.get::<_, i64>(0))?)
        .map_err(|_| SqliteStoreError::ResponseTooLarge)?;
    *remaining = remaining
        .checked_sub(size)
        .ok_or(SqliteStoreError::ResponseTooLarge)?;
    Ok(())
}

fn root_summaries(conn: &Connection) -> Result<Vec<ThreadSummary>, SqliteStoreError> {
    let mut stmt = conn.prepare(
        "SELECT t.thread_id, COUNT(m.ord), MAX(m.rowid), \
         (SELECT message_json FROM messages WHERE thread_id=t.thread_id ORDER BY ord ASC LIMIT 1) \
         FROM threads t LEFT JOIN messages m ON m.thread_id=t.thread_id \
         WHERE t.parent_thread_id IS NULL AND t.deleted_at IS NULL AND t.is_compaction=0 \
                 AND NOT EXISTS (SELECT 1 FROM thread_scopes s WHERE s.thread_id=t.thread_id AND s.run_id IS NOT NULL) \
         GROUP BY t.thread_id ORDER BY COALESCE(MAX(m.rowid),0) DESC, t.thread_id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(ThreadSummary {
            thread_id: row.get(0)?,
            msg_count: row.get(1)?,
            last_rowid: row.get::<_, Option<i64>>(2)?.unwrap_or(0),
            first_message_json: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

fn skills(conn: &Connection) -> Result<Vec<SkillRecord>, SqliteStoreError> {
    let mut stmt =
        conn.prepare("SELECT name, path, description, body_hash FROM skills ORDER BY name ASC")?;
    let rows = stmt.query_map([], skill_from_row)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

fn activations(conn: &Connection, thread_id: &str) -> Result<Vec<SkillRecord>, SqliteStoreError> {
    let mut stmt = conn.prepare(
        "SELECT a.skill_name, a.path, COALESCE(s.description,''), a.body_hash \
         FROM skill_activations a LEFT JOIN skills s ON s.name=a.skill_name \
         WHERE a.thread_id=?1 ORDER BY a.activated_at ASC, a.skill_name ASC",
    )?;
    let rows = stmt.query_map([thread_id], skill_from_row)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
}

fn skill_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SkillRecord> {
    Ok(SkillRecord {
        name: row.get(0)?,
        path: row.get(1)?,
        description: row.get(2)?,
        body_hash: row.get(3)?,
    })
}

fn usage_lines(conn: &Connection, thread_id: &str) -> Result<Vec<String>, SqliteStoreError> {
    let totals = usage_for_thread(conn, thread_id)?;
    let mut lines = vec![format!(
        "this thread: {} calls · in {} tok · out {} tok · cache-read {} tok · reasoning {} tok · cost {} USD",
        totals.api_calls,
        totals.input_tokens,
        totals.output_tokens,
        totals.cache_read_tokens,
        totals.reasoning_tokens,
        totals
            .cost_usd
            .map(|cost| format!("${cost:.4}"))
            .unwrap_or_else(|| "—".into())
    )];

    let mut stmt = conn.prepare(
        "SELECT COALESCE(model,''), COUNT(*), COALESCE(SUM(input_tokens),0), \
         COALESCE(SUM(output_tokens),0), SUM(cost_usd) FROM message_usage \
         GROUP BY model ORDER BY COALESCE(SUM(input_tokens),0)+COALESCE(SUM(output_tokens),0) DESC, model ASC LIMIT 10",
    )?;
    let models = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, Option<f64>>(4)?,
        ))
    })?;
    for model in models {
        let (model, calls, input, output, cost) = model?;
        lines.push(format!(
            "{}: {} calls · in {} tok · out {} tok · cost {} USD",
            if model.is_empty() {
                "(unknown)"
            } else {
                &model
            },
            calls,
            input,
            output,
            cost.map(|value| format!("${value:.4}"))
                .unwrap_or_else(|| "—".into())
        ));
    }

    let since = now_unix() as f64 - 90.0 * 86400.0;
    let mut stmt = conn.prepare(
        "SELECT CAST(created_at/86400.0 AS INTEGER), COUNT(*), \
         COALESCE(SUM(input_tokens),0), COALESCE(SUM(output_tokens),0) \
         FROM message_usage WHERE created_at>=?1 GROUP BY 1 ORDER BY 1 ASC LIMIT 14",
    )?;
    let days = stmt.query_map([since], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;
    for day in days {
        let (day, calls, input, output) = day?;
        lines.push(format!(
            "day {day}: {calls} calls · in {input} tok · out {output} tok"
        ));
    }
    Ok(lines)
}

fn usage_for_thread(conn: &Connection, thread_id: &str) -> Result<UsageTotals, SqliteStoreError> {
    conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(input_tokens),0), COALESCE(SUM(output_tokens),0), \
         COALESCE(SUM(cache_read_tokens),0), COALESCE(SUM(reasoning_tokens),0), SUM(cost_usd) \
         FROM message_usage WHERE thread_id=?1",
        [thread_id],
        |row| {
            Ok(UsageTotals {
                api_calls: row.get(0)?,
                input_tokens: row.get(1)?,
                output_tokens: row.get(2)?,
                cache_read_tokens: row.get(3)?,
                cache_write_tokens: 0,
                reasoning_tokens: row.get(4)?,
                cost_usd: row.get(5)?,
            })
        },
    )
    .map_err(Into::into)
}

fn root_history(
    conn: &Connection,
    thread_id: &str,
) -> Result<(usize, usize, usize), SqliteStoreError> {
    let total: (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(length(CAST(message_json AS BLOB))),0) \
         FROM messages WHERE thread_id=?1",
        [thread_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let compaction = conn
        .query_row(
            "SELECT summary, up_to_order FROM compactions WHERE thread_id=?1 ORDER BY ord DESC LIMIT 1",
            [thread_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?;
    let (history_count, history_bytes) = match compaction {
        Some((summary, cutoff)) => {
            let summary = InfinityMessage::Assistant {
                content: AssistantContent::text(format!(
                    "[Compacted conversation summary]\n{summary}"
                )),
            };
            let summary_bytes = serde_json::to_string(&summary)?.len();
            let tail: (i64, i64) = conn.query_row(
                "SELECT COUNT(*), COALESCE(SUM(length(CAST(message_json AS BLOB))),0) \
                 FROM messages WHERE thread_id=?1 AND ord>=?2",
                params![thread_id, cutoff],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            (
                tail.0 + 1,
                usize::try_from(tail.1)
                    .unwrap_or(usize::MAX)
                    .saturating_add(summary_bytes),
            )
        }
        None => (total.0, usize::try_from(total.1).unwrap_or(usize::MAX)),
    };
    let total_bytes = usize::try_from(total.1).unwrap_or(usize::MAX);
    Ok((
        usize::try_from(history_count).unwrap_or(usize::MAX),
        history_bytes,
        total_bytes.saturating_sub(history_bytes),
    ))
}

const ROOT_SUMMARIES: &str = "
    SELECT coalesce(sum(512 + length(CAST(t.thread_id AS BLOB)) + coalesce(
        (SELECT length(CAST(message_json AS BLOB)) FROM messages
         WHERE thread_id=t.thread_id ORDER BY ord ASC LIMIT 1), 0)), 0)
    FROM threads t
    WHERE t.parent_thread_id IS NULL AND t.deleted_at IS NULL AND t.is_compaction=0";

// The profile lookup reports a missing row after preflight.
const AGENT_PROFILE: &str = "
    SELECT coalesce(sum(512 + length(CAST(profile_id AS BLOB)) +
        length(CAST(system_prompt AS BLOB)) + length(CAST(worker_preamble AS BLOB)) +
        length(CAST(name AS BLOB))), 0)
    FROM agent_profiles WHERE profile_id=?1";

const SCOPED_MEMORY: &str = "
    SELECT coalesce(sum(512 + length(CAST(scope_thread_id AS BLOB)) +
        length(CAST(key AS BLOB)) + length(CAST(value AS BLOB))), 0)
    FROM memory WHERE deleted_at IS NULL AND root_thread_id=coalesce(
        (SELECT root_thread_id FROM threads WHERE thread_id=?1), ?1)";

const SKILLS: &str = "
    SELECT coalesce(sum(512 + length(CAST(name AS BLOB)) +
        length(CAST(path AS BLOB)) + length(CAST(description AS BLOB)) +
        length(CAST(body_hash AS BLOB))), 0)
    FROM skills";

const ACTIVATIONS: &str = "
    SELECT coalesce(sum(512 + length(CAST(skill_name AS BLOB)) +
        length(CAST(path AS BLOB)) + length(CAST(body_hash AS BLOB))), 0)
    FROM skill_activations WHERE thread_id=?1";

const CONTEXT_MESSAGES: &str = "
    SELECT coalesce(sum(512 + length(CAST(message_json AS BLOB))), 0)
    FROM messages WHERE thread_id=?1";

const COMPACTIONS: &str = "
    SELECT coalesce(sum(512 + length(CAST(summary AS BLOB))), 0)
    FROM compactions WHERE thread_id=?1";

const USAGE_MODELS: &str = "
    SELECT coalesce(sum(512 + coalesce(length(CAST(model AS BLOB)), 0)), 0)
    FROM (SELECT DISTINCT model FROM message_usage)";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::DEFAULT_AGENT_PROFILE_ID;

    #[test]
    fn snapshot_source_preflight_rejects_large_persisted_memory() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("snapshot.db")).unwrap();
        db.upsert_memory("root", "root", "large", &"x".repeat(4096))
            .unwrap();

        assert!(matches!(
            db.session_snapshot_sources("root", DEFAULT_AGENT_PROFILE_ID, 1024),
            Err(SqliteStoreError::ResponseTooLarge)
        ));
    }

    #[test]
    fn snapshot_sources_include_the_database_agent_profile() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("snapshot.db")).unwrap();
        db.lock()
            .unwrap()
            .execute(
                "INSERT INTO threads (thread_id, root_thread_id) VALUES ('root', 'root')",
                [],
            )
            .unwrap();
        db.lock()
            .unwrap()
            .execute(
                "UPDATE agent_profiles
                 SET system_prompt='database root', worker_preamble='database worker'
                 WHERE profile_id=?1",
                [DEFAULT_AGENT_PROFILE_ID],
            )
            .unwrap();

        let sources = db
            .session_snapshot_sources("root", DEFAULT_AGENT_PROFILE_ID, 1024 * 1024)
            .unwrap();

        assert_eq!(sources.agent_profile.system_prompt, "database root");
        assert_eq!(sources.agent_profile.worker_preamble, "database worker");
    }

    #[test]
    fn snapshot_sources_report_a_missing_agent_profile() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("snapshot.db")).unwrap();
        let conn = db.lock().unwrap();
        conn.execute(
            "INSERT INTO threads (thread_id, root_thread_id) VALUES ('root', 'root')",
            [],
        )
        .unwrap();
        conn.execute(
            "DELETE FROM agent_profiles WHERE profile_id=?1",
            [DEFAULT_AGENT_PROFILE_ID],
        )
        .unwrap();
        drop(conn);

        assert!(matches!(
            db.session_snapshot_sources("root", DEFAULT_AGENT_PROFILE_ID, 8 * 1024),
            Err(SqliteStoreError::AgentProfileUnavailable)
        ));
    }

    #[test]
    fn snapshot_source_preflight_rejects_an_oversized_agent_profile() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("snapshot.db")).unwrap();
        let conn = db.lock().unwrap();
        conn.execute(
            "INSERT INTO threads (thread_id, root_thread_id) VALUES ('root', 'root')",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE agent_profiles SET system_prompt=?1 WHERE profile_id=?2",
            params!["x".repeat(4096), DEFAULT_AGENT_PROFILE_ID],
        )
        .unwrap();
        drop(conn);

        assert!(matches!(
            db.session_snapshot_sources("root", DEFAULT_AGENT_PROFILE_ID, 8 * 1024),
            Err(SqliteStoreError::ResponseTooLarge)
        ));
    }

    #[test]
    fn snapshot_source_preflight_charges_short_rows_for_serialized_overhead() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("snapshot.db")).unwrap();
        let conn = db.lock().unwrap();
        for index in 0..16 {
            let thread_id = format!("r{index}");
            conn.execute(
                "INSERT INTO threads (thread_id, root_thread_id) VALUES (?1, ?1)",
                [&thread_id],
            )
            .unwrap();
        }
        drop(conn);

        assert!(matches!(
            db.session_snapshot_sources("r0", DEFAULT_AGENT_PROFILE_ID, 8 * 1024),
            Err(SqliteStoreError::ResponseTooLarge)
        ));
    }

    #[test]
    fn snapshot_source_reads_stay_on_preflight_transaction_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.db");
        let db = Db::open(&path).unwrap();
        db.lock()
            .unwrap()
            .execute(
                "INSERT INTO threads (thread_id, root_thread_id) VALUES ('root', 'root')",
                [],
            )
            .unwrap();
        db.upsert_memory("root", "root", "before", "small").unwrap();

        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "busy_timeout", 5000).unwrap();
        let mut db_conn = db.lock().unwrap();
        let tx = db_conn.transaction().unwrap();
        let sources = collect_snapshot_sources(&tx, "root", DEFAULT_AGENT_PROFILE_ID, 1024 * 1024, || {
            conn.execute(
                "INSERT INTO memory (root_thread_id, scope_thread_id, key, value, created_at, deleted_at) VALUES ('root','root','during',?1,0,NULL)",
                [&"x".repeat(200 * 1024)],
            )
            .unwrap();
        })
        .unwrap();
        tx.commit().unwrap();

        assert_eq!(sources.memory.len(), 1);
        assert_eq!(sources.memory[0].key, "before");
    }
}
