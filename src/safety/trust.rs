//! Record provenance in the same transaction as the content it describes.
use super::{metadata, Source};
use infinity_agent_core::message::InfinityMessage;
use rusqlite::{params, Connection, OptionalExtension, Result};

pub(crate) fn mark(conn: &Connection, thread: &str, reason: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO thread_trust(thread_id,tainted,reason,updated_at)
      VALUES(?1,1,?2,unixepoch()) ON CONFLICT(thread_id) DO UPDATE SET
      tainted=1,reason=excluded.reason,updated_at=excluded.updated_at WHERE thread_trust.tainted=0",
        params![thread, reason],
    )?;
    Ok(())
}

pub(crate) fn reason(conn: &Connection, thread: &str) -> Result<Option<String>> {
    // Existing children may have inherited their ancestor's history before
    // provenance was introduced. UNION also bounds a corrupt parent cycle.
    conn.query_row(
        "WITH RECURSIVE lineage(id) AS (
            SELECT ?1 UNION SELECT t.parent_thread_id FROM threads t
            JOIN lineage l ON t.thread_id=l.id WHERE t.parent_thread_id IS NOT NULL)
         SELECT reason FROM thread_trust JOIN lineage ON id=thread_id
         WHERE tainted=1 ORDER BY thread_id=?1 DESC,thread_id LIMIT 1",
        [thread],
        |row| row.get(0),
    )
    .optional()
}

pub(crate) fn inherit(conn: &Connection, parent: &str, child: &str) -> Result<()> {
    if reason(conn, parent)?.is_some() {
        mark(conn, child, "inherited untrusted parent context")?;
    }
    Ok(())
}

pub(crate) fn message(
    conn: &Connection,
    thread: &str,
    ord: i64,
    msg: &InfinityMessage,
) -> Result<()> {
    let mut tool_call = None;
    let mut untrusted = None;
    let source = match msg {
        InfinityMessage::ToolCall { call, .. } => {
            tool_call = Some(call.id.as_str());
            untrusted = Some(metadata(&call.function.name).is_none_or(|(_, flag)| flag));
            Source::LocalTool
        }
        InfinityMessage::ToolResult { result, .. } => {
            // Missing or reused call identifiers never downgrade an untrusted result.
            let external: bool = conn.query_row(
                "SELECT COALESCE(MAX(produces_untrusted),1)
               FROM message_trust WHERE thread_id=?1 AND call_id=?2",
                params![thread, result.id],
                |r| r.get(0),
            )?;
            if external || result.id.is_empty() {
                Source::ExternalUntrusted
            } else {
                Source::LocalTool
            }
        }
        InfinityMessage::SubscriptionEvent { .. }
        | InfinityMessage::User {
            content: infinity_provider_protocol::message::UserContent::ToolResult(_),
        } => Source::ExternalUntrusted,
        InfinityMessage::User { .. } => {
            let workflow: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM thread_scopes
                WHERE thread_id=?1 AND run_id IS NOT NULL)",
                [thread],
                |r| r.get(0),
            )?;
            if workflow {
                Source::Workflow
            } else {
                Source::Owner
            }
        }
        _ => Source::LocalTool,
    };
    let label = match source {
        Source::Owner => "owner",
        Source::Workflow => "workflow",
        Source::LocalTool => "local_tool",
        Source::ExternalUntrusted => {
            mark(conn, thread, "untrusted tool or subscription output")?;
            "external_untrusted"
        }
    };
    conn.execute("INSERT INTO message_trust(thread_id,ord,source,call_id,produces_untrusted)
       VALUES(?1,?2,?3,?4,?5) ON CONFLICT(thread_id,ord) DO UPDATE SET
       source=excluded.source,call_id=excluded.call_id,produces_untrusted=excluded.produces_untrusted",
       params![thread,ord,label,tool_call,untrusted])?;
    Ok(())
}

/// A JSON object can hide arbitrary text in keys. Only typed scalars, or
/// arrays consisting solely of typed scalars, constitute clean extraction.
pub(crate) fn structured(value: &serde_json::Value) -> bool {
    use serde_json::Value::*;
    match value {
        Number(_) | Bool(_) | Null => true,
        Array(values) => values.iter().all(structured),
        Object(fields) => fields.is_empty(),
        String(_) => false,
    }
}

pub(crate) fn bind(conn: &Connection, thread: &str, reviewer: bool) -> Result<()> {
    let dirty: bool = conn.query_row(
        "SELECT COALESCE(b.tainted,1) OR (?2 AND EXISTS(
      SELECT 1 FROM run_artifact_epochs a LEFT JOIN artifact_trust t USING(run_id,generation)
      WHERE a.run_id=s.run_id AND COALESCE(t.tainted,1)))
      FROM thread_scopes s LEFT JOIN brief_trust b USING(run_id,node_key,branch_id,attempt)
      WHERE s.thread_id=?1",
        params![thread, reviewer],
        |r| r.get(0),
    )?;
    if dirty {
        mark(conn, thread, "untrusted workflow brief or snapshot")?;
    }
    Ok(())
}

pub(crate) fn snapshot(conn: &Connection, run: &str, generation: i64) -> Result<()> {
    let producer: Option<String> = conn.query_row(
        "SELECT n.thread_id FROM run_artifacts a
         LEFT JOIN node_runs n USING(run_id,node_key,branch_id,attempt)
         WHERE a.run_id=?1",
        [run],
        |r| r.get(0),
    )?;
    let tainted = match producer {
        Some(id) => reason(conn, &id)?.is_some(),
        None => true,
    };
    conn.execute(
        "INSERT INTO artifact_trust(run_id,generation,tainted) VALUES(?1,?2,?3)",
        params![run, generation, tainted],
    )?;
    Ok(())
}
