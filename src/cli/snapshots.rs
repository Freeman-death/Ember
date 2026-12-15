use ember::agent::Session;

use super::tui_driver::SharedApp;

fn collect_usage_lines(session: &Session, thread_id: &str) -> Vec<String> {
    let mut usage_lines: Vec<String> = Vec::new();
    if let Ok(t) = session.db.usage_for_thread(thread_id) {
        usage_lines.push(format!(
            "this thread: {} calls · in {} tok · out {} tok · cache-read {} tok · reasoning {} tok · cost {} USD",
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
            usage_lines.push(format!(
                "{}: {} calls · in {} tok · out {} tok · cost {} USD",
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
    let since = ember::store::now_unix() as f64 - 90.0 * 86400.0;
    if let Ok(days) = session.db.usage_by_day(since) {
        for d in days.iter().take(14) {
            usage_lines.push(format!(
                "day {}: {} calls · in {} tok · out {} tok",
                d.day, d.api_calls, d.input_tokens, d.output_tokens
            ));
        }
    }
    usage_lines
}

fn collect_tools_lines() -> Vec<String> {
    let mut tools_lines: Vec<String> = Vec::new();
    for name in ember::tools::TOOL_NAMES {
        let perm = match *name {
            "write" | "edit" | "shell" | "run_delayed_job" => "approval unless allow",
            _ => "auto",
        };
        tools_lines.push(format!("{name}  ·  {perm}"));
    }
    for name in [
        "spawn_thread",
        "report_to_parent",
        "close_thread",
        "send_message_to_child",
        "cancel_subscription",
        "sleep_until_event_or_input",
    ] {
        tools_lines.push(format!("{name}  ·  upstream built-in · auto"));
    }
    tools_lines
}

/// Build the host-supplied overlay snapshots (context/usage/sessions/
/// memory/tools/skills) from the live session. Called at startup and
/// after every turn so overlays always show measured, current data.
pub(crate) async fn refresh_tui_snapshots(session: &Session, app: &SharedApp) {
    use ember::tui::{MemoryItem, SessionItem};
    let snapshot = session.context_breakdown().await;
    // Usage lines from persisted provider-reported rows (exact; NULL
    // cost shown as `—` here only, per P4 S5 — this is a report).
    let thread_id = session.thread_id();
    let usage_lines = collect_usage_lines(session, &thread_id);
    // Sessions: root threads, most recently active first.
    let sessions: Vec<SessionItem> = session
        .db
        .list_root_threads()
        .unwrap_or_default()
        .into_iter()
        .map(|r| SessionItem {
            is_current: r.thread_id == thread_id,
            id: r.thread_id,
            title: snippet_from_message_json(&r.first_message_json),
            updated_label: format!("{} msgs", r.msg_count),
            msg_count: r.msg_count as usize,
        })
        .collect();
    // Memory: live recalled rows for this thread (the resolve set).
    let now = ember::store::now_unix();
    let memory_items: Vec<MemoryItem> = session
        .db
        .recall_memory(&thread_id)
        .unwrap_or_default()
        .into_iter()
        .map(|row| MemoryItem {
            id: row.id,
            key: row.key,
            value: row.value,
            age_label: age_label(now - row.created_at),
        })
        .collect();
    let tools_lines = collect_tools_lines();
    let _ = session.refresh_skill_registry();
    let skills_lines: Vec<String> = session
        .db
        .list_skills()
        .unwrap_or_default()
        .into_iter()
        .map(|s| format!("{}: {} ({})", s.name, s.description, s.path))
        .collect();
    if let Ok(mut frame) = app.lock() {
        let guard = frame.edit();
        guard.set_context_snapshot(snapshot);
        guard.set_usage_lines(usage_lines);
        guard.set_sessions(sessions);
        guard.set_memory_items(memory_items);
        guard.set_tools_lines(tools_lines);
        guard.set_skills_lines(skills_lines);
    }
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

/// Extract a title snippet from a stored message JSON: the first
/// string value longer than a few chars (recursively), squashed.
fn snippet_from_message_json(json: &str) -> String {
    fn find(v: &serde_json::Value) -> Option<String> {
        match v {
            serde_json::Value::String(s) if s.trim().len() > 3 => Some(s.clone()),
            serde_json::Value::Array(a) => a.iter().find_map(find),
            serde_json::Value::Object(m) => {
                // Prefer obvious text-bearing keys.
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
