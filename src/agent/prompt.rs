use crate::approver::Approver;
use crate::store::Db;
use crate::tools;
use infinity_agent_core::system::local::ChannelSender;
use infinity_agent_core::system::{NoRapHttp, ThreadConfig, ThreadConfigSource};
use infinity_agent_core::ThreadId;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

#[cfg(test)]
pub(crate) const LEGACY_SYSTEM_PROMPT: &str = "\
You are Ember, a local-first coding agent running in the user's project workspace. \
Be direct and precise. Use the available tools to inspect and modify code instead of guessing \
about file contents. Read-only tools (read, list, search) are safe to use freely. \
Write, edit, and shell tools may be declined by the user; if a tool result says execution was \
denied, do not retry the same action — explain and ask how to proceed. \
The run_delayed_job tool starts work in a separate worker process and yields until its result \
arrives; use it only for genuinely delayed/asynchronous work the user asked to background. \
Paths are confined to the workspace root. Report completed work with the exact files/commands \
involved, and say plainly when something is unverified. \
For independent tasks, spawn a worker thread with the spawn_thread tool using \
fresh_context true and self-contained instructions (the worker does not see this \
conversation, so spell out every path and goal). Workers are read-only: they can \
inspect the workspace with read/list/search and report back with report_to_parent \
or close_thread, but they cannot modify files or run commands. Use stop_child only \
when a worker is stuck or over budget; otherwise let it finish and report. \
Use remember {key, value} to store a durable scoped-memory fact for this thread tree. \
Skills are explicit-only: the prompt may list discovered skills by name/description, \
but a skill body is active only after you call load_skill with the exact name; \
never assume a skill is active unless you activated it for this thread. \
P2 workflows: use workflow_create/workflow_status to track versioned \
app/service runs. Approval and staging promotion are bound to the exact \
artifact revision (workflow_approve, then workflow_promote for staging or \
workflow_preview for a service private preview); failed test/review \
evidence blocks them, and send/publish/dns each need separate approval. \
You cannot record test or review evidence with a tool — tests run via the \
CLI test command and review must come from a distinct reviewer.";

#[cfg(test)]
pub(crate) const LEGACY_WORKER_PREAMBLE: &str = "\
You are a worker thread spawned by a parent Ember thread. You are read-only: \
use read/list/search to inspect the workspace, but do not modify files, run \
commands, or spawn further threads. Finish by reporting your findings to your \
parent with close_thread (report_to_parent: ...) or report_to_parent.";

/// Per-thread tools/prompt resolution (upstream `ThreadConfigSource`):
/// roots get the full Ember toolset plus the session's selected system prompt.
/// Other threads get the read-only worker toolset plus a worker preamble. Scope is derived from the
/// persisted `threads` table (`Db::thread_parent`), so it survives
/// restart and re-resolves on every thread load. Built-in tools
/// (`spawn_thread`, `report_to_parent`, `close_thread`, ...) are appended
/// upstream on top of whatever this returns.
pub struct EmberThreadConfigSource {
    pub db: Db,
    pub profile_id: Rc<std::cell::RefCell<String>>,
    pub workspace: Arc<tools::local::Workspace>,
    pub approver: Arc<dyn Approver>,
    pub child_max_tool_calls: u64,
    pub data_dir: PathBuf,
    pub stop_sender: tools::subagent::StopChildSender,
}

/// Byte lengths of the resolve-time prompt sections (P4 §3 `/context`:
/// measured from the actual assembled strings, never re-derived).
#[derive(Clone, Debug, Default)]
pub struct PromptSectionBytes {
    pub system: usize,
    pub catalogue: usize,
    pub activated_skills: usize,
    pub activated_names: Vec<String>,
    pub memory: usize,
    pub memory_rows: usize,
}

/// Fail closed: only a thread row that provably has no parent is a
/// root. A lookup error, or a thread with no row yet (e.g. a
/// harness-spawned compaction child), resolves as a read-only worker —
/// never as a full-toolset root.
pub fn is_worker_thread(db: &Db, thread_id: &str) -> bool {
    match db.thread_parent(thread_id) {
        Ok(Some(_)) => true,
        Ok(None) => !db.thread_exists_row(thread_id).unwrap_or(false),
        Err(_) => true,
    }
}

/// Assemble the resolve-time system prompt (the exact string
/// `EmberThreadConfigSource::resolve` injects), returning it with the
/// byte length of each appended section. Single source of truth for
/// both injection and `/context` measurement.
pub fn assemble_prompt(
    db: &Db,
    thread_id: &str,
    is_worker: bool,
) -> Result<(String, PromptSectionBytes), crate::store::SqliteStoreError> {
    let profile_id = db.selected_agent_profile_id()?;
    assemble_profile_prompt(db, &profile_id, thread_id, is_worker)
}

pub(super) fn assemble_profile_prompt(
    db: &Db,
    profile_id: &str,
    thread_id: &str,
    is_worker: bool,
) -> Result<(String, PromptSectionBytes), crate::store::SqliteStoreError> {
    let profile = db.agent_profile(profile_id)?;
    let mut sections = PromptSectionBytes::default();
    let mut prompt = if is_worker {
        format!("{}\n\n{}", profile.system_prompt, profile.worker_preamble)
    } else {
        profile.system_prompt
    };
    sections.system = prompt.len();
    // Root catalogue: names/descriptions only, never bodies (slice 6).
    if !is_worker {
        if let Ok(skills) = db.list_skills() {
            if !skills.is_empty() {
                let start = prompt.len();
                prompt.push_str(
                    "\n\nAvailable skills (activate explicitly with load_skill; bodies are not included until activated):",
                );
                for s in &skills {
                    prompt.push_str(&format!("\n- {}: {}", s.name, s.description));
                }
                sections.catalogue = prompt.len() - start;
            }
        }
    }
    // Activated skill bodies for THIS thread only, hash-verified at
    // resolve time (slice 6; applies from the next resolve after
    // activation, per the upstream per-Thread config cache).
    if let Ok(activated) = db.activated_skills(thread_id) {
        let start = prompt.len();
        for rec in &activated {
            if let Some((name, body)) =
                crate::skills::verified_skill_body(std::path::Path::new(&rec.path), &rec.body_hash)
            {
                sections.activated_names.push(name.clone());
                prompt.push_str(&format!(
                    "\n\n<activated_skill name=\"{name}\">\n{}\n</activated_skill>",
                    body.trim()
                ));
            }
        }
        sections.activated_skills = prompt.len() - start;
    }
    // Scoped memory recall (slice 5): fresh threads see only their
    // own scope; inherit threads see ancestors up to the spawn
    // cutoff; tombstoned threads recall nothing.
    if let Ok(rows) = db.recall_memory(thread_id) {
        if !rows.is_empty() {
            let start = prompt.len();
            sections.memory_rows = rows.len();
            prompt.push_str("\n\n[scoped memory]");
            for row in &rows {
                prompt.push_str(&format!("\n- {}: {}", row.key, row.value));
            }
            sections.memory = prompt.len() - start;
        }
    }
    Ok((prompt, sections))
}

#[async_trait::async_trait(?Send)]
impl ThreadConfigSource<ChannelSender, NoRapHttp> for EmberThreadConfigSource {
    async fn resolve(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<ThreadConfig<ChannelSender, NoRapHttp>, Box<dyn std::error::Error + Send + Sync>>
    {
        if self.db.is_workflow_thread(thread_id.as_str())? {
            return Err("workflow threads cannot resume in interactive sessions".into());
        }
        let is_worker = is_worker_thread(&self.db, thread_id.as_str());
        let (prompt, _sections) = assemble_profile_prompt(
            &self.db,
            &self.profile_id.borrow(),
            thread_id.as_str(),
            is_worker,
        )?;
        if is_worker {
            let tools = tools::worker_tools(
                &self.workspace,
                &self.approver,
                &self.db,
                self.child_max_tool_calls,
            );
            Ok(ThreadConfig {
                tools: tools.into_iter().map(Rc::from).collect(),
                extra_system_prompt: Some(prompt),
                rap_notifier: None,
            })
        } else {
            let tools = tools::all_tools(
                &self.workspace,
                &self.approver,
                &self.db,
                self.data_dir.clone(),
                self.child_max_tool_calls,
                self.stop_sender.clone(),
            );
            Ok(ThreadConfig {
                tools: tools.into_iter().map(Rc::from).collect(),
                extra_system_prompt: Some(prompt),
                rap_notifier: None,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_assembly_reads_root_and_worker_text_from_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("prompt.db")).unwrap();
        db.lock()
            .unwrap()
            .execute(
                "UPDATE agent_profiles
                 SET system_prompt='database root', worker_preamble='database worker'
                 WHERE profile_id=?1",
                [crate::store::DEFAULT_AGENT_PROFILE_ID],
            )
            .unwrap();

        let (root_prompt, root_sections) = assemble_prompt(&db, "root", false).unwrap();
        let (worker_prompt, worker_sections) = assemble_prompt(&db, "worker", true).unwrap();

        assert_eq!(root_prompt, "database root");
        assert_eq!(worker_prompt, "database root\n\ndatabase worker");
        assert_eq!(root_sections.system, "database root".len());
        assert_eq!(
            worker_sections.system,
            "database root\n\ndatabase worker".len()
        );
    }

    #[tokio::test]
    async fn thread_config_uses_the_pinned_profile_for_root_and_worker() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("prompt.db")).unwrap();
        db.lock()
            .unwrap()
            .execute_batch(
                "INSERT INTO threads(thread_id, root_thread_id) VALUES ('root', 'root');
                 INSERT INTO agent_profiles (profile_id, name, system_prompt, worker_preamble)
                 VALUES ('focused', 'Focused', 'Focused root', 'Focused worker');",
            )
            .unwrap();
        db.select_agent_profile("focused").unwrap();
        let (stop_sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let source = EmberThreadConfigSource {
            profile_id: Rc::new(std::cell::RefCell::new(
                db.selected_agent_profile_id().unwrap(),
            )),
            db: db.clone(),
            workspace: Arc::new(tools::local::Workspace::new(dir.path().to_path_buf())),
            approver: Arc::new(crate::approver::PolicyApprover {
                mode: "deny".into(),
                audit_path: None,
            }),
            child_max_tool_calls: 10,
            data_dir: dir.path().to_path_buf(),
            stop_sender,
        };
        db.select_agent_profile(crate::store::DEFAULT_AGENT_PROFILE_ID)
            .unwrap();

        let root = source.resolve(&ThreadId::from("root")).await.unwrap();
        let worker = source.resolve(&ThreadId::from("worker")).await.unwrap();
        assert_eq!(root.extra_system_prompt.as_deref(), Some("Focused root"));
        assert_eq!(
            worker.extra_system_prompt.as_deref(),
            Some("Focused root\n\nFocused worker")
        );
        assert!(worker.tools.len() < root.tools.len());
    }

    #[test]
    fn prompt_assembly_propagates_a_missing_profile() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("prompt.db")).unwrap();
        db.lock()
            .unwrap()
            .execute(
                "DELETE FROM agent_profiles WHERE profile_id=?1",
                [crate::store::DEFAULT_AGENT_PROFILE_ID],
            )
            .unwrap();

        assert!(matches!(
            assemble_prompt(&db, "root", false),
            Err(crate::store::SqliteStoreError::AgentProfileUnavailable)
        ));
    }
}
