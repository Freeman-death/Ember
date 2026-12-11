//! Infinity conversation/state stores (moved verbatim from
//! store.rs, T00 Q5).

use super::errors::err;
use super::{now_unix, Db, SqliteStoreError};
use async_trait::async_trait;
use infinity_agent_core::message::InfinityMessage;
use infinity_agent_core::system::UserChoice;
use infinity_agent_core::traits::{ConversationStore, SpawnContext, StateStore};
use infinity_agent_core::ThreadId;
use rusqlite::{params, OptionalExtension};
use std::collections::HashSet;

#[derive(Clone)]
pub struct SqliteConversationStore {
    pub db: Db,
    pub max_depth: usize,
    pub max_concurrent: usize,
}

impl SqliteConversationStore {
    pub fn new(db: Db) -> Self {
        Self::with_limits(db, 1, 4)
    }

    pub fn with_limits(db: Db, max_depth: usize, max_concurrent: usize) -> Self {
        Self {
            db,
            max_depth,
            max_concurrent,
        }
    }
}
#[derive(Clone)]
pub struct SqliteStateStore(pub Db);

#[async_trait]
impl ConversationStore for SqliteConversationStore {
    type Error = SqliteStoreError;

    async fn ensure_root_thread(&self, thread_id: &ThreadId<str>) -> Result<(), Self::Error> {
        let conn = self.db.lock()?;
        conn.execute(
            "INSERT OR IGNORE INTO threads (thread_id, parent_thread_id, root_thread_id) VALUES (?1, NULL, ?1)",
            params![thread_id.as_str()],
        )
        .map_err(err)?;
        Ok(())
    }

    async fn thread_exists(&self, thread_id: &ThreadId<str>) -> Result<bool, Self::Error> {
        let conn = self.db.lock()?;
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM threads WHERE thread_id=?1",
                params![thread_id.as_str()],
                |r| r.get(0),
            )
            .map_err(err)?;
        Ok(n > 0)
    }

    async fn load_history_up_to(
        &self,
        session_id: &ThreadId<str>,
        start_from: Option<i64>,
        up_to: Option<i64>,
    ) -> Result<Vec<InfinityMessage>, Self::Error> {
        let start = start_from.unwrap_or(0).max(0);
        let limit: i64 = match up_to {
            Some(u) => (u - start).max(0),
            None => -1,
        };
        let conn = self.db.lock()?;
        let mut stmt = conn
            .prepare("SELECT message_json FROM messages WHERE thread_id=?1 ORDER BY ord ASC LIMIT ?2 OFFSET ?3")
            .map_err(err)?;
        let rows = stmt
            .query_map(params![session_id.as_str(), limit, start], |r| {
                r.get::<_, String>(0)
            })
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            let json = row.map_err(err)?;
            let msg: InfinityMessage = serde_json::from_str(&json).map_err(err)?;
            out.push(msg);
        }
        Ok(out)
    }

    async fn append_messages(
        &self,
        session_id: &ThreadId<str>,
        messages: Vec<(InfinityMessage, String)>,
    ) -> Result<(), Self::Error> {
        // Peek (do NOT pop) pending provider usage for this thread — up to
        // the number of assistant/tool-call rows in this batch. Entries are
        // consumed from the queue only after the transaction below commits,
        // so any failure before commit leaves them queued for a retry.
        let assistant_count = messages
            .iter()
            .filter(|(m, _)| {
                matches!(
                    m,
                    InfinityMessage::Assistant { .. } | InfinityMessage::ToolCall { .. }
                )
            })
            .count();
        let pending = self
            .db
            .peek_pending_usage(session_id.as_str(), assistant_count);
        fn tok(v: Option<u64>) -> Option<i64> {
            v.map(|n| i64::try_from(n).unwrap_or(i64::MAX))
        }
        let mut consumed = 0usize;
        let mut conn = self.db.lock()?;
        let tx = conn.transaction().map_err(err)?;
        let start: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(ord)+1,0) FROM messages WHERE thread_id=?1",
                params![session_id.as_str()],
                |r| r.get(0),
            )
            .map_err(err)?;
        for (offset, (msg, dedup_id)) in messages.iter().enumerate() {
            let next = start + offset as i64;
            let json = serde_json::to_string(msg).map_err(err)?;
            tx.execute(
                "INSERT INTO messages (thread_id, ord, dedup_id, message_json) VALUES (?1,?2,?3,?4)",
                params![session_id.as_str(), next, dedup_id, json],
            )
            .map_err(err)?;
            // Persist queued provider usage for this assistant/tool-call
            // message in the SAME transaction. INSERT OR IGNORE: a usage
            // conflict must never lose the message. A non-conflict usage
            // insert error is likewise logged and skipped — the message
            // still commits (usage is best-effort accounting; messages are
            // the record). The peeked entry counts as consumed either way
            // so later pairings stay aligned. User/tool-result rows never
            // consume usage; unconsumed pending entries (completions that
            // appended no message) stay queued for the next row.
            if matches!(
                msg,
                InfinityMessage::Assistant { .. } | InfinityMessage::ToolCall { .. }
            ) {
                if let Some(u) = pending.get(consumed) {
                    let inserted = tx.execute(
                        "INSERT OR IGNORE INTO message_usage (thread_id, ord, model, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, reasoning_tokens, cost_usd, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                        params![
                            session_id.as_str(),
                            next,
                            u.model,
                            tok(u.input_tokens),
                            tok(u.output_tokens),
                            tok(u.cache_read_tokens),
                            tok(u.cache_write_tokens),
                            tok(u.reasoning_tokens),
                            u.cost_usd,
                            u.created_at,
                        ],
                    );
                    if let Err(e) = inserted {
                        eprintln!(
                            "ember: usage insert failed for thread {} ord {} \
                             (message kept): {e}",
                            session_id.as_str(),
                            next
                        );
                    }
                    consumed += 1;
                }
            }
        }
        tx.commit().map_err(err)?;
        self.db.consume_pending_usage(session_id.as_str(), consumed);
        Ok(())
    }

    async fn spawn_thread(
        &self,
        parent_thread_id: &ThreadId<str>,
        spawn_tool_call_id: &rap_protocol::ToolCallId<str>,
        is_for_subscription_event: bool,
        context: SpawnContext,
    ) -> Result<ThreadId, Self::Error> {
        let new_id = ThreadId::from(uuid::Uuid::new_v4().to_string());
        let (spawn_order, fresh) = match context {
            SpawnContext::InheritUpTo(order) => (Some(order as i64), 0),
            SpawnContext::Fresh => (Some(0), 1),
        };
        // NOTE: the upstream trait carries no compaction flag at spawn time;
        // compaction children are flagged afterwards via
        // `mark_thread_as_compaction`, where the scope role is flipped to
        // "compaction". The guard therefore applies here to every spawn,
        // and the concurrency count below excludes rows already flagged
        // `is_compaction=1` (P1 doc §2.3.2 / Q8 transient caveat).
        let mut conn = self.db.lock()?;
        let root: String = conn
            .query_row(
                "SELECT root_thread_id FROM threads WHERE thread_id=?1",
                params![parent_thread_id.as_str()],
                |r| r.get(0),
            )
            .optional()
            .map_err(err)?
            .unwrap_or_else(|| parent_thread_id.as_str().to_string());
        // Root depth is 0; a child of the root is depth 1 (its parent's
        // ancestor chain is empty), matching `get_ancestor_chain` length.
        let child_depth = Db::ancestor_count(&conn, parent_thread_id.as_str())? + 1;
        if child_depth as usize > self.max_depth {
            return Err(err(format!(
                "depth limit exceeded: child depth {} exceeds max_depth={}",
                child_depth, self.max_depth
            )));
        }
        let open_children: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM threads WHERE root_thread_id=?1 AND parent_thread_id IS NOT NULL AND closed=0 AND is_compaction=0",
                params![root],
                |r| r.get(0),
            )
            .map_err(err)?;
        if open_children.max(0) as usize >= self.max_concurrent {
            return Err(err(format!(
                "concurrency limit exceeded: max_concurrent={} open children already exist for root {}",
                self.max_concurrent, root
            )));
        }
        let tx = conn.transaction().map_err(err)?;
        // Slice-5 spawn cutoff: memory rows with id <= this stay visible
        // to an inherit-context child (fresh children sever ancestors).
        let spawn_memory_seq: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(id),0) FROM memory WHERE root_thread_id=?1",
                params![root],
                |r| r.get(0),
            )
            .map_err(err)?;
        tx.execute(
            "INSERT INTO threads (thread_id, parent_thread_id, root_thread_id, spawn_message_order, spawn_tool_call_id, is_subscription, fresh_context, spawn_memory_seq) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![new_id.as_str(), parent_thread_id.as_str(), root.as_str(), spawn_order, spawn_tool_call_id.as_str(), is_for_subscription_event as i64, fresh, spawn_memory_seq],
        )
        .map_err(err)?;
        tx.execute(
            "INSERT INTO thread_scopes (thread_id, parent_thread_id, root_thread_id, role, depth, spawned_at) VALUES (?1,?2,?3,'worker',?4,?5)",
            params![new_id.as_str(), parent_thread_id.as_str(), root, child_depth, now_unix()],
        )
        .map_err(err)?;
        tx.commit().map_err(err)?;
        Ok(new_id)
    }

    async fn is_thread_closed(&self, thread_id: &ThreadId<str>) -> Result<bool, Self::Error> {
        self.flag(thread_id, "closed").await
    }
    async fn close_thread(&self, thread_id: &ThreadId<str>) -> Result<(), Self::Error> {
        let conn = self.db.lock()?;
        conn.execute(
            "UPDATE threads SET closed=1 WHERE thread_id=?1",
            params![thread_id.as_str()],
        )
        .map_err(err)?;
        Ok(())
    }
    async fn is_subscription_event_thread(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<bool, Self::Error> {
        self.flag(thread_id, "is_subscription").await
    }
    async fn is_fresh_context_thread(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<bool, Self::Error> {
        self.flag(thread_id, "fresh_context").await
    }

    async fn get_thread_parent_info(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Option<(ThreadId, rap_protocol::ToolCallId)>, Self::Error> {
        let conn = self.db.lock()?;
        let row = conn
            .query_row(
                "SELECT parent_thread_id, spawn_tool_call_id FROM threads WHERE thread_id=?1",
                params![thread_id.as_str()],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                    ))
                },
            )
            .optional()
            .map_err(err)?;
        Ok(match row {
            Some((Some(parent), Some(tool_call))) => Some((
                ThreadId::from(parent),
                rap_protocol::ToolCallId::from(tool_call),
            )),
            _ => None,
        })
    }

    async fn get_ancestor_chain(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Vec<(ThreadId, i64)>, Self::Error> {
        let conn = self.db.lock()?;
        let mut result = Vec::new();
        let mut current = thread_id.as_str().to_string();
        loop {
            let row = conn
                .query_row(
                    "SELECT parent_thread_id, spawn_message_order FROM threads WHERE thread_id=?1",
                    params![current],
                    |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<i64>>(1)?)),
                )
                .optional()
                .map_err(err)?;
            let Some((Some(parent), order)) = row else {
                break;
            };
            result.push((ThreadId::from(parent.clone()), order.unwrap_or(0)));
            current = parent;
        }
        result.reverse();
        Ok(result)
    }

    async fn mark_thread_as_compaction(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<(), Self::Error> {
        let conn = self.db.lock()?;
        conn.execute(
            "UPDATE threads SET is_compaction=1 WHERE thread_id=?1",
            params![thread_id.as_str()],
        )
        .map_err(err)?;
        // Compaction is only flagged after spawn (upstream trait has no
        // compaction flag at spawn time), so flip/create the scope row here.
        Db::ensure_scope_row(&conn, thread_id.as_str(), "compaction")?;
        conn.execute(
            "UPDATE thread_scopes SET role='compaction' WHERE thread_id=?1",
            params![thread_id.as_str()],
        )
        .map_err(err)?;
        Ok(())
    }
    async fn is_compaction_thread(&self, thread_id: &ThreadId<str>) -> Result<bool, Self::Error> {
        self.flag(thread_id, "is_compaction").await
    }
    async fn get_thread_spawn_order(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Option<i64>, Self::Error> {
        let conn = self.db.lock()?;
        let v = conn
            .query_row(
                "SELECT spawn_message_order FROM threads WHERE thread_id=?1",
                params![thread_id.as_str()],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()
            .map_err(err)?;
        Ok(v.flatten())
    }

    async fn save_compaction_summary(
        &self,
        thread_id: &ThreadId<str>,
        summary: &str,
        up_to_order: i64,
    ) -> Result<(), Self::Error> {
        let conn = self.db.lock()?;
        let next: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(ord)+1,0) FROM compactions WHERE thread_id=?1",
                params![thread_id.as_str()],
                |r| r.get(0),
            )
            .map_err(err)?;
        conn.execute(
            "INSERT INTO compactions (thread_id, ord, up_to_order, summary) VALUES (?1,?2,?3,?4)",
            params![thread_id.as_str(), next, up_to_order, summary],
        )
        .map_err(err)?;
        Ok(())
    }

    async fn load_latest_compaction_summary_up_to(
        &self,
        thread_id: &ThreadId<str>,
        up_to_order: Option<i64>,
    ) -> Result<Option<(String, i64)>, Self::Error> {
        let conn = self.db.lock()?;
        let row = match up_to_order {
            Some(u) => conn
                .query_row(
                    "SELECT summary, up_to_order FROM compactions WHERE thread_id=?1 AND up_to_order<=?2 ORDER BY ord DESC LIMIT 1",
                    params![thread_id.as_str(), u],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()
                .map_err(err)?,
            None => conn
                .query_row(
                    "SELECT summary, up_to_order FROM compactions WHERE thread_id=?1 ORDER BY ord DESC LIMIT 1",
                    params![thread_id.as_str()],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .optional()
                .map_err(err)?,
        };
        Ok(row)
    }
}

impl SqliteConversationStore {
    async fn flag(
        &self,
        thread_id: &ThreadId<str>,
        column: &str,
    ) -> Result<bool, SqliteStoreError> {
        // column is from a fixed internal allowlist of literal names.
        let allowed = [
            "closed",
            "is_subscription",
            "is_compaction",
            "fresh_context",
        ];
        if !allowed.contains(&column) {
            return Err(err("bad flag column"));
        }
        let conn = self.db.lock()?;
        let sql = format!("SELECT {column} FROM threads WHERE thread_id=?1");
        let v = conn
            .query_row(&sql, params![thread_id.as_str()], |r| {
                r.get::<_, Option<i64>>(0)
            })
            .optional()
            .map_err(err)?;
        Ok(v.flatten().unwrap_or(0) != 0)
    }
}

#[async_trait]
impl StateStore for SqliteStateStore {
    type Error = SqliteStoreError;

    async fn get_processed_ids(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<HashSet<String>, Self::Error> {
        let conn = self.0.lock()?;
        let mut stmt = conn
            .prepare("SELECT message_id FROM processed_ids WHERE thread_id=?1")
            .map_err(err)?;
        let rows = stmt
            .query_map(params![thread_id.as_str()], |r| r.get::<_, String>(0))
            .map_err(err)?;
        let mut out = HashSet::new();
        for row in rows {
            out.insert(row.map_err(err)?);
        }
        Ok(out)
    }

    async fn add_processed_message_ids(
        &self,
        thread_id: &ThreadId<str>,
        message_ids: Vec<String>,
    ) -> Result<(), Self::Error> {
        let conn = self.0.lock()?;
        for id in &message_ids {
            conn.execute(
                "INSERT OR IGNORE INTO processed_ids (thread_id, message_id) VALUES (?1,?2)",
                params![thread_id.as_str(), id],
            )
            .map_err(err)?;
        }
        Ok(())
    }

    async fn get_metadata(
        &self,
        root_thread_id: &ThreadId<str>,
    ) -> Result<Option<serde_json::Value>, Self::Error> {
        let conn = self.0.lock()?;
        let v = conn
            .query_row(
                "SELECT value_json FROM metadata WHERE root_thread_id=?1",
                params![root_thread_id.as_str()],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(err)?;
        match v {
            Some(text) => Ok(Some(serde_json::from_str(&text).map_err(err)?)),
            None => Ok(None),
        }
    }

    async fn set_metadata(
        &self,
        root_thread_id: &ThreadId<str>,
        metadata: serde_json::Value,
    ) -> Result<(), Self::Error> {
        let conn = self.0.lock()?;
        let text = serde_json::to_string(&metadata).map_err(err)?;
        conn.execute(
            "INSERT INTO metadata (root_thread_id, value_json) VALUES (?1,?2) ON CONFLICT(root_thread_id) DO UPDATE SET value_json=excluded.value_json",
            params![root_thread_id.as_str(), text],
        )
        .map_err(err)?;
        Ok(())
    }

    async fn get_active_subscriptions(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Vec<rap_protocol::ToolCallId>, Self::Error> {
        let conn = self.0.lock()?;
        let mut stmt = conn
            .prepare("SELECT tool_call_id FROM subscriptions WHERE thread_id=?1")
            .map_err(err)?;
        let rows = stmt
            .query_map(params![thread_id.as_str()], |r| r.get::<_, String>(0))
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(rap_protocol::ToolCallId::from(row.map_err(err)?));
        }
        Ok(out)
    }

    async fn add_active_subscription(
        &self,
        thread_id: &ThreadId<str>,
        tool_call_id: &rap_protocol::ToolCallId<str>,
    ) -> Result<(), Self::Error> {
        let conn = self.0.lock()?;
        conn.execute(
            "INSERT OR IGNORE INTO subscriptions (thread_id, tool_call_id) VALUES (?1,?2)",
            params![thread_id.as_str(), tool_call_id.as_str()],
        )
        .map_err(err)?;
        Ok(())
    }

    async fn remove_active_subscription(
        &self,
        thread_id: &ThreadId<str>,
        tool_call_id: &rap_protocol::ToolCallId<str>,
    ) -> Result<(), Self::Error> {
        let conn = self.0.lock()?;
        conn.execute(
            "DELETE FROM subscriptions WHERE thread_id=?1 AND tool_call_id=?2",
            params![thread_id.as_str(), tool_call_id.as_str()],
        )
        .map_err(err)?;
        Ok(())
    }

    async fn add_pending_user_choice(
        &self,
        thread_id: &ThreadId<str>,
        choice: UserChoice,
    ) -> Result<(), Self::Error> {
        let conn = self.0.lock()?;
        let text = serde_json::to_string(&choice).map_err(err)?;
        conn.execute(
            "INSERT INTO pending_choices (thread_id, choice_id, choice_json) VALUES (?1,?2,?3) ON CONFLICT(thread_id, choice_id) DO UPDATE SET choice_json=excluded.choice_json",
            params![thread_id.as_str(), choice.id.as_str(), text],
        )
        .map_err(err)?;
        Ok(())
    }

    async fn remove_pending_user_choice(
        &self,
        thread_id: &ThreadId<str>,
        choice_id: &rap_protocol::ChoiceId<str>,
    ) -> Result<(), Self::Error> {
        let conn = self.0.lock()?;
        conn.execute(
            "DELETE FROM pending_choices WHERE thread_id=?1 AND choice_id=?2",
            params![thread_id.as_str(), choice_id.as_str()],
        )
        .map_err(err)?;
        Ok(())
    }

    async fn get_pending_user_choices(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Vec<UserChoice>, Self::Error> {
        let conn = self.0.lock()?;
        let mut stmt = conn
            .prepare("SELECT choice_json FROM pending_choices WHERE thread_id=?1")
            .map_err(err)?;
        let rows = stmt
            .query_map(params![thread_id.as_str()], |r| r.get::<_, String>(0))
            .map_err(err)?;
        let mut out = Vec::new();
        for row in rows {
            let text = row.map_err(err)?;
            out.push(serde_json::from_str(&text).map_err(err)?);
        }
        Ok(out)
    }
}
