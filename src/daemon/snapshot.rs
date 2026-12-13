//! Session snapshot builder (T01 slice 6): the measured overlay
//! data a socket TUI client needs, built from the live daemon
//! session (same sources as the in-process `refresh_tui_snapshots`).

use crate::agent::Session;
use crate::daemon::protocol::{MemoryItemView, ModelItemView, SessionItemView, SessionSnapshot};
use crate::store::SqliteStoreError;
use std::time::Duration;

use super::transport::MAX_RESPONSE_BYTES;

// ------------------------------------------------------------ snapshots

async fn collect_model_items(session: &Session) -> (Vec<ModelItemView>, Option<usize>) {
    use crate::tui::format_context_len;
    let selection = session.current_selection();
    let mut items: Vec<ModelItemView> = Vec::new();
    let mut context_limit: Option<usize> = None;
    for info in session.registry.infos().to_vec() {
        let Some(provider) = session.registry.get(&info.id) else {
            continue;
        };
        let Ok(models) = tokio::time::timeout(Duration::from_secs(15), provider.list_models())
            .await
            .unwrap_or_else(|_| Err("list_models timed out".into()))
        else {
            continue;
        };
        for m in models {
            let is_current = info.id == selection.provider_id
                && selection.model_id.as_deref() == Some(m.model_id.as_str());
            if is_current {
                context_limit = Some(m.context_window);
            }
            let mut meta = format!("{} ctx", format_context_len(m.context_window));
            if is_current {
                meta.push_str(" · recent");
            }
            items.push(ModelItemView {
                provider_id: info.id.clone(),
                model_id: m.model_id,
                meta,
                context_limit: Some(m.context_window),
            });
        }
    }
    (items, context_limit)
}

fn collect_usage_lines(session: &Session, thread_id: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    if let Ok(t) = session.db.usage_for_thread(thread_id) {
        lines.push(format!(
            "this thread: {} calls · in {} tok · out {} tok · cache-read {} · reasoning {} · cost {}",
            t.api_calls,
            t.input_tokens,
            t.output_tokens,
            t.cache_read_tokens,
            t.reasoning_tokens,
            t.cost_usd.map(|c| format!("${c:.4}")).unwrap_or_else(|| "—".into())
        ));
    }
    if let Ok(models) = session.db.usage_by_model() {
        for m in models.iter().take(10) {
            lines.push(format!(
                "{}: {} calls · in {} tok · out {} tok · cost {}",
                if m.model.is_empty() {
                    "(unknown)"
                } else {
                    &m.model
                },
                m.api_calls,
                m.input_tokens,
                m.output_tokens,
                m.cost_usd
                    .map(|c| format!("${c:.4}"))
                    .unwrap_or_else(|| "—".into())
            ));
        }
    }
    let since = crate::store::now_unix() as f64 - 90.0 * 86400.0;
    if let Ok(days) = session.db.usage_by_day(since) {
        for d in days.iter().take(14) {
            lines.push(format!(
                "day {}: {} calls · in {} tok · out {} tok",
                d.day, d.api_calls, d.input_tokens, d.output_tokens
            ));
        }
    }
    lines
}

fn collect_tools_lines() -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for name in crate::tools::TOOL_NAMES {
        let perm = match *name {
            "write" | "edit" | "shell" | "run_delayed_job" => "approval unless allow",
            _ => "auto",
        };
        lines.push(format!("{name}  ·  {perm}"));
    }
    for name in [
        "spawn_thread",
        "report_to_parent",
        "close_thread",
        "send_message_to_child",
        "cancel_subscription",
        "sleep_until_event_or_input",
    ] {
        lines.push(format!("{name}  ·  upstream built-in · auto"));
    }
    lines
}

fn age_label(age_secs: i64) -> String {
    let a = age_secs.max(0);
    if a < 3600 {
        format!("{}m", a / 60)
    } else if a < 86400 {
        format!("{}h", a / 3600)
    } else {
        format!("{}d", a / 86400)
    }
}

fn snippet_from_message_json(json: &str) -> String {
    fn find(v: &serde_json::Value) -> Option<String> {
        match v {
            serde_json::Value::String(s) if s.trim().len() > 3 => Some(s.clone()),
            serde_json::Value::Array(a) => a.iter().find_map(find),
            serde_json::Value::Object(m) => {
                for k in ["text", "content", "message"] {
                    if let Some(inner) = m.get(k) {
                        if let Some(s) = find(inner) {
                            return Some(s);
                        }
                    }
                }
                m.values().find_map(find)
            }
            _ => None,
        }
    }
    let v: serde_json::Value = serde_json::from_str(json).unwrap_or(serde_json::Value::Null);
    let s = find(&v).unwrap_or_default();
    let squashed: String = s
        .chars()
        .map(|c| if c == '\n' { ' ' } else { c })
        .take(56)
        .collect();
    if squashed.is_empty() {
        "(no messages)".to_string()
    } else {
        squashed
    }
}

/// Build the full overlay snapshot from the live session (the same
/// measured sources the in-process host reads).
pub(crate) async fn build_snapshot(
    session: &Session,
    turn_active: bool,
) -> Result<SessionSnapshot, SqliteStoreError> {
    let thread_id = session.thread_id();
    let _ = session.refresh_skill_registry();
    session
        .db
        .check_snapshot_sources(&thread_id, MAX_RESPONSE_BYTES)?;
    let selection = session.current_selection();
    let model_label = selection
        .model_id
        .clone()
        .unwrap_or_else(|| selection.provider_id.clone());
    let (model_items, context_limit) = collect_model_items(session).await;
    let breakdown = session.context_breakdown().await;
    let usage_lines = collect_usage_lines(session, &thread_id);
    let sessions: Vec<SessionItemView> = session
        .db
        .list_root_threads()
        .unwrap_or_default()
        .into_iter()
        .map(|r| SessionItemView {
            is_current: r.thread_id == thread_id,
            id: r.thread_id,
            title: snippet_from_message_json(&r.first_message_json),
            updated_label: format!("{} msgs", r.msg_count),
            msg_count: r.msg_count as usize,
        })
        .collect();
    let now = crate::store::now_unix();
    let memory_items: Vec<MemoryItemView> = session
        .db
        .recall_memory(&thread_id)
        .unwrap_or_default()
        .into_iter()
        .map(|row| MemoryItemView {
            id: row.id,
            key: row.key,
            value: row.value,
            age_label: age_label(now - row.created_at),
        })
        .collect();
    let skills_lines: Vec<String> = session
        .db
        .list_skills()
        .unwrap_or_default()
        .into_iter()
        .map(|s| format!("{}: {} ({})", s.name, s.description, s.path))
        .collect();
    Ok(SessionSnapshot {
        root_thread_id: thread_id,
        model_label,
        context_limit,
        suppress_tps: session.config.fake_model,
        turn_active,
        model_items,
        context_segments: breakdown
            .segments
            .iter()
            .map(|s| (s.label.clone(), s.bytes))
            .collect(),
        compacted_away_bytes: breakdown.compacted_away_bytes,
        usage_lines,
        sessions,
        memory_items,
        tools_lines: collect_tools_lines(),
        skills_lines,
    })
}

pub(super) fn snapshot_error(error: &SqliteStoreError) -> super::session::AttachError {
    use super::session::AttachError;
    match error {
        SqliteStoreError::ResponseTooLarge => AttachError::SnapshotTooLarge,
        _ => AttachError::Unavailable,
    }
}
