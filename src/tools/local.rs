//! Synchronous local coding tools: read, list, search, write, edit, shell.
//!
//! Safeguards for v1 (permissions/isolation are designed to grow more
//! sophisticated without changing tool shapes):
//! * every path is confined to the workspace root (symlinks resolved on the
//!   existing prefix; `..` escapes rejected),
//! * write/edit/shell require approval through the shared `Approver`,
//! * shell children inherit only an allowlisted environment
//!   (`crate::sys::env`; extra names via `EMBER_SHELL_ENV_ALLOW`),
//! * outputs are truncated, shell runs time out.

use crate::approver::{Approver, Decision};
use crate::store::Db;
use async_trait::async_trait;
use infinity_agent_core::system::local::ChannelSender;
use infinity_agent_core::tools::{Tool, ToolContext};
use infinity_provider_protocol::message::{Text, ToolResult, ToolResultContent};
use rap_protocol::{ProviderCallId, ToolCallId};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub struct Workspace {
    pub root: PathBuf,
}

impl Workspace {
    pub fn new(root: PathBuf) -> Self {
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        Self { root }
    }

    /// Resolve `path` (relative to workspace or absolute) and verify the
    /// result stays inside the workspace.
    ///
    /// Resolution is component-wise, like the kernel's: each
    /// existing component is canonicalized, symlinks are followed
    /// (bounded, like the kernel's 40), and `..` pops the
    /// *resolved* prefix. The previous implementation rebuilt the
    /// path from a canonicalized existing prefix plus a lexical
    /// suffix, which silently reset to the lexical path whenever
    /// the suffix was absolute — so `ws/link -> /outside` resolved
    /// back inside the workspace and writes followed the link out
    /// (found by the T00 Q10 symlink property test). For
    /// not-yet-existing tails the components cannot be symlinks,
    /// so lexical appends there are exact.
    pub fn resolve_inside(&self, path: &str) -> Result<PathBuf, String> {
        let raw = Path::new(path);
        let joined = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            self.root.join(raw)
        };
        let joined = if joined.is_absolute() {
            joined
        } else {
            std::env::current_dir()
                .map(|d| d.join(&joined))
                .unwrap_or(joined)
        };
        let mut queue: std::collections::VecDeque<PathPart> =
            path_parts(&joined).into_iter().collect();
        let mut cur = PathBuf::new();
        let mut links_followed = 0usize;
        while let Some(part) = queue.pop_front() {
            match part {
                PathPart::Anchor(a) => cur = a,
                PathPart::Parent => {
                    cur.pop();
                }
                PathPart::Name(name) => {
                    let next = cur.join(&name);
                    match std::fs::symlink_metadata(&next) {
                        Ok(md) if md.file_type().is_symlink() => {
                            links_followed += 1;
                            if links_followed > 40 {
                                return Err(format!(
                                    "path '{path}' has too many symlinks (possible loop)"
                                ));
                            }
                            let target = std::fs::read_link(&next).map_err(|e| {
                                format!("path '{path}': cannot resolve symlink: {e}")
                            })?;
                            for p in path_parts(&target).into_iter().rev() {
                                queue.push_front(p);
                            }
                        }
                        Ok(_) => {
                            cur = std::fs::canonicalize(&next).unwrap_or(next);
                        }
                        Err(_) => {
                            cur = next;
                        }
                    }
                }
            }
        }
        let root_canon = std::fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
        if cur == root_canon || cur.starts_with(&root_canon) {
            Ok(cur)
        } else {
            Err(format!(
                "path '{path}' escapes workspace {}",
                self.root.display()
            ))
        }
    }
}

/// One component of a path being resolved by
/// [`Workspace::resolve_inside`]; `.` components are dropped.
enum PathPart {
    /// Absolute anchor (`/` on unix, prefix/root on windows).
    Anchor(PathBuf),
    Parent,
    Name(std::ffi::OsString),
}

fn path_parts(p: &Path) -> Vec<PathPart> {
    let mut out = Vec::new();
    for comp in p.components() {
        match comp {
            Component::RootDir => out.push(PathPart::Anchor(PathBuf::from("/"))),
            Component::Prefix(pfx) => out.push(PathPart::Anchor(PathBuf::from(pfx.as_os_str()))),
            Component::CurDir => {}
            Component::ParentDir => out.push(PathPart::Parent),
            Component::Normal(name) => out.push(PathPart::Name(name.to_os_string())),
        }
    }
    out
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        format!(
            "{}…[truncated {} chars]",
            s.chars().take(max_chars).collect::<String>(),
            s.chars().count() - max_chars
        )
    }
}

fn result(id: &ToolCallId<str>, text: String) -> ToolResult {
    ToolResult {
        id: id.as_str().to_owned(),
        call_id: None,
        content: vec![ToolResultContent::Text(Text { text })],
    }
}

fn arg_str<'a>(args: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(|v| v.as_str())
}

/// Pure worker-runtime gate decision (P1 §2.3.3).
///
/// * root threads (`is_worker == false`) are never gated;
/// * a mutating call from a worker thread is a scope error (no approval
///   is ever sought for it);
/// * a read-only call from a worker thread is a budget error once the
///   post-increment tool-call count exceeds `child_max_tool_calls`.
///   A cap of `0` therefore means zero reads are allowed: the first
///   read (count 1) already exceeds it.
pub fn worker_gate_error(
    is_worker: bool,
    mutating: bool,
    tool_calls_after_increment: u64,
    child_max_tool_calls: u64,
) -> Option<String> {
    if !is_worker {
        return None;
    }
    if mutating {
        return Some(
            "Error: worker threads are read-only: mutating tools are not available in worker threads; report results to the parent instead"
                .to_string(),
        );
    }
    if tool_calls_after_increment > child_max_tool_calls {
        return Some(format!(
            "Error: worker tool-call budget exceeded: tool_calls={tool_calls_after_increment} exceeds child tool-call budget {child_max_tool_calls}; report results to the parent instead"
        ));
    }
    None
}

#[cfg(unix)]
use crate::sys::process::{kill_group, process_group_alive, GroupSignal};

/// Terminate the shell child's whole process group: SIGTERM, poll up to
/// ~2s for the group to disappear, then SIGKILL if anything remains.
/// The pid may not have been published yet (spawn race) — poll briefly
/// for it; a poisoned lock is recovered rather than panicking.
#[cfg(unix)]
fn terminate_process_group(pid_shared: &Arc<Mutex<Option<i32>>>) {
    let read_pid = |pid_shared: &Arc<Mutex<Option<i32>>>| -> Option<i32> {
        match pid_shared.lock() {
            Ok(slot) => *slot,
            Err(poisoned) => *poisoned.into_inner(),
        }
    };
    let deadline = std::time::Instant::now() + Duration::from_millis(500);
    let mut pid = read_pid(pid_shared);
    while pid.is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
        pid = read_pid(pid_shared);
    }
    let Some(pid) = pid else {
        return;
    };
    if pid <= 1 {
        return;
    }
    if !process_group_alive(pid) {
        // Already exited (e.g. it finished just as the timeout fired).
        return;
    }
    let _ = kill_group(pid, GroupSignal::Term);
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        if !process_group_alive(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if process_group_alive(pid) {
        let _ = kill_group(pid, GroupSignal::Kill);
    }
}

pub struct LocalTools {
    pub workspace: Arc<Workspace>,
    pub approver: Arc<dyn Approver>,
    pub db: Db,
    pub child_max_tool_calls: u64,
}

impl LocalTools {
    /// Bound approval (P1 T7): the decision binds
    /// `(tool, args_json, thread_id, tool_call_id)` in prompt + audit.
    fn approve_bound(
        &self,
        tool: &str,
        args: &serde_json::Value,
        thread_id: &str,
        tool_call_id: &str,
    ) -> bool {
        let summary = format!("{tool} {}", serde_json::to_string(args).unwrap_or_default());
        matches!(
            self.approver
                .approve_bound(tool, &summary, thread_id, tool_call_id),
            Decision::Allow
        )
    }

    fn do_read(&self, args: &serde_json::Value) -> String {
        let Some(path) = arg_str(args, "path") else {
            return "Error: read requires string arg 'path'".into();
        };
        let resolved = match self.workspace.resolve_inside(path) {
            Ok(p) => p,
            Err(e) => return format!("Error: {e}"),
        };
        match std::fs::read_to_string(&resolved) {
            Ok(content) => {
                let max_lines = args
                    .get("max_lines")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(2000) as usize;
                let lines: Vec<&str> = content.lines().collect();
                let shown: Vec<String> = lines
                    .iter()
                    .take(max_lines)
                    .enumerate()
                    .map(|(i, l)| format!("{}|{}", i + 1, l))
                    .collect();
                let mut out = shown.join("\n");
                if lines.len() > max_lines {
                    out.push_str(&format!("\n…[{} more lines]", lines.len() - max_lines));
                }
                truncate(&out, 60_000)
            }
            Err(e) => format!("Error: cannot read {}: {e}", resolved.display()),
        }
    }

    fn do_list(&self, args: &serde_json::Value) -> String {
        let path = arg_str(args, "path").unwrap_or(".");
        let resolved = match self.workspace.resolve_inside(path) {
            Ok(p) => p,
            Err(e) => return format!("Error: {e}"),
        };
        let depth_limit = args.get("max_depth").and_then(|v| v.as_u64()).unwrap_or(3) as usize;
        let mut out = Vec::new();
        fn walk(dir: &Path, root: &Path, depth: usize, limit: usize, out: &mut Vec<String>) {
            if depth > limit || out.len() > 1000 {
                return;
            }
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            let mut items: Vec<PathBuf> =
                entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
            items.sort();
            for item in items {
                let rel = item
                    .strip_prefix(root)
                    .unwrap_or(&item)
                    .display()
                    .to_string();
                if item.is_dir() {
                    out.push(format!("{rel}/"));
                    walk(&item, root, depth + 1, limit, out);
                } else {
                    out.push(rel);
                }
            }
        }
        if resolved.is_dir() {
            walk(&resolved, &self.workspace.root, 0, depth_limit, &mut out);
            if out.is_empty() {
                "(empty directory)".into()
            } else {
                out.join("\n")
            }
        } else if resolved.exists() {
            resolved.display().to_string()
        } else {
            format!("Error: {} does not exist", resolved.display())
        }
    }

    fn do_search(&self, args: &serde_json::Value) -> String {
        let Some(query) = arg_str(args, "query") else {
            return "Error: search requires string arg 'query'".into();
        };
        let path = arg_str(args, "path").unwrap_or(".");
        let resolved = match self.workspace.resolve_inside(path) {
            Ok(p) => p,
            Err(e) => return format!("Error: {e}"),
        };
        let mut hits = Vec::new();
        let mut stack = vec![resolved];
        let mut visited_files = 0usize;
        while let Some(current) = stack.pop() {
            if hits.len() > 200 || visited_files > 5000 {
                break;
            }
            if current.is_dir() {
                if let Ok(entries) = std::fs::read_dir(&current) {
                    for entry in entries.flatten() {
                        let p = entry.path();
                        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                        if p.is_dir()
                            && (name == ".git" || name == "target" || name == "node_modules")
                        {
                            continue;
                        }
                        stack.push(p);
                    }
                }
            } else if current.is_file() {
                visited_files += 1;
                if let Ok(content) = std::fs::read_to_string(&current) {
                    if content.len() > 1_000_000 {
                        continue;
                    }
                    for (i, line) in content.lines().enumerate() {
                        if line.contains(query) {
                            let rel = current
                                .strip_prefix(&self.workspace.root)
                                .unwrap_or(&current)
                                .display()
                                .to_string();
                            hits.push(format!("{rel}:{}: {}", i + 1, truncate(line.trim(), 300)));
                            if hits.len() > 200 {
                                break;
                            }
                        }
                    }
                }
            }
        }
        if hits.is_empty() {
            format!("No matches for '{query}'")
        } else {
            hits.join("\n")
        }
    }

    fn do_write(&self, args: &serde_json::Value) -> String {
        let (Some(path), Some(content)) = (arg_str(args, "path"), arg_str(args, "content")) else {
            return "Error: write requires string args 'path' and 'content'".into();
        };
        let resolved = match self.workspace.resolve_inside(path) {
            Ok(p) => p,
            Err(e) => return format!("Error: {e}"),
        };
        if let Some(parent) = resolved.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                return format!("Error: cannot create parent dir: {e}");
            }
        }
        match std::fs::write(&resolved, content) {
            Ok(()) => format!("Wrote {} bytes to {}", content.len(), resolved.display()),
            Err(e) => format!("Error: cannot write {}: {e}", resolved.display()),
        }
    }

    fn do_edit(&self, args: &serde_json::Value) -> String {
        let (Some(path), Some(old), Some(new)) = (
            arg_str(args, "path"),
            arg_str(args, "old_string"),
            arg_str(args, "new_string"),
        ) else {
            return "Error: edit requires string args 'path', 'old_string', 'new_string'".into();
        };
        let resolved = match self.workspace.resolve_inside(path) {
            Ok(p) => p,
            Err(e) => return format!("Error: {e}"),
        };
        let content = match std::fs::read_to_string(&resolved) {
            Ok(c) => c,
            Err(e) => return format!("Error: cannot read {}: {e}", resolved.display()),
        };
        let count = content.matches(old).count();
        if count != 1 {
            return format!(
                "Error: edit target must occur exactly once (found {count}) in {}",
                resolved.display()
            );
        }
        let updated = content.replacen(old, new, 1);
        match std::fs::write(&resolved, updated) {
            Ok(()) => format!("Edited {}", resolved.display()),
            Err(e) => format!("Error: cannot write {}: {e}", resolved.display()),
        }
    }

    fn do_shell(&self, args: &serde_json::Value) -> String {
        let Some(command) = arg_str(args, "command") else {
            return "Error: shell requires string arg 'command'".into();
        };
        let timeout_secs = args
            .get("timeout_secs")
            .and_then(|v| v.as_u64())
            .unwrap_or(120)
            .min(600);
        let cwd = match arg_str(args, "cwd") {
            Some(c) => match self.workspace.resolve_inside(c) {
                Ok(p) => p,
                Err(e) => return format!("Error: {e}"),
            },
            None => self.workspace.root.clone(),
        };
        // Run with timeout via a blocking thread + channel recv_timeout.
        // On unix the child starts its own session/process group so a
        // timeout can terminate the whole group, not just the leader.
        let (tx, rx) = std::sync::mpsc::channel();
        let pid_shared = Arc::new(Mutex::new(None::<i32>));
        let pid_for_thread = Arc::clone(&pid_shared);
        let command_owned = command.to_string();
        let cwd_owned = cwd;
        let handle = std::thread::spawn(move || {
            // Prefer zsh (the macOS default), fall back to bash/sh so the
            // shell tool also works on stock Linux (e.g. minimal containers
            // without zsh installed).
            const SHELL_CANDIDATES: [&str; 3] = ["/bin/zsh", "/bin/bash", "/bin/sh"];
            let mut last_err: Option<std::io::Error> = None;
            let mut child_opt = None;
            for shell in SHELL_CANDIDATES {
                let mut cmd = Command::new(shell);
                cmd.arg("-lc").arg(&command_owned).current_dir(&cwd_owned);
                // Allowlist-only child env (T00 Q6): clears the
                // inherited env, then re-adds PATH/HOME/LC_*/… plus
                // any EMBER_SHELL_ENV_ALLOW names. A denylist leaked
                // e.g. MY_WEIRD_KEY; the allowlist cannot.
                crate::sys::env::apply_allowlisted_env(&mut cmd);
                cmd.stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                #[cfg(unix)]
                crate::sys::process::detach(&mut cmd);
                match cmd.spawn() {
                    Ok(child) => {
                        child_opt = Some(child);
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        last_err = Some(e);
                        continue;
                    }
                    Err(e) => {
                        last_err = Some(e);
                        break;
                    }
                }
            }
            let Some(child) = child_opt else {
                let err = last_err
                    .unwrap_or_else(|| std::io::Error::other("no shell candidate available"));
                let _ = tx.send(Err(err));
                return;
            };
            // Publish the pid before waiting so the waiting thread can
            // signal the whole process group on timeout.
            match pid_for_thread.lock() {
                Ok(mut slot) => *slot = Some(child.id() as i32),
                Err(poisoned) => *poisoned.into_inner() = Some(child.id() as i32),
            }
            let out = child.wait_with_output();
            let _ = tx.send(out);
        });
        match rx.recv_timeout(Duration::from_secs(timeout_secs)) {
            Ok(Ok(output)) => {
                let _ = handle.join();
                let stdout = truncate(&String::from_utf8_lossy(&output.stdout), 30_000);
                let stderr = truncate(&String::from_utf8_lossy(&output.stderr), 30_000);
                format!(
                    "exit_code={}\n--- stdout ---\n{}\n--- stderr ---\n{}",
                    output
                        .status
                        .code()
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "signal".into()),
                    stdout,
                    stderr
                )
            }
            Ok(Err(e)) => format!("Error: failed to run shell command: {e}"),
            Err(_) => {
                // Timed out: terminate the child's whole process group
                // (SIGTERM, brief poll, SIGKILL), then reap with a
                // bounded wait instead of leaving it running detached.
                #[cfg(unix)]
                {
                    terminate_process_group(&pid_shared);
                    if rx.recv_timeout(Duration::from_secs(2)).is_ok() {
                        let _ = handle.join();
                    }
                    // Otherwise dropping `handle` detaches the worker
                    // rather than blocking past the timeout return.
                }
                #[cfg(not(unix))]
                {
                    let _ = handle;
                }
                format!("Error: shell command timed out after {timeout_secs}s (process group was terminated)")
            }
        }
    }
}

pub struct ReadTool(pub LocalTools);
pub struct ListTool(pub LocalTools);
pub struct SearchTool(pub LocalTools);
pub struct WriteTool(pub LocalTools);
pub struct EditTool(pub LocalTools);
pub struct ShellTool(pub LocalTools);

macro_rules! sync_impl {
    ($ty:ty, $tool_name:literal, $desc:literal, $params:expr, $method:ident, $mutating:expr) => {
        #[async_trait]
        impl Tool<ChannelSender> for $ty {
            fn name(&self) -> &str {
                $tool_name
            }
            fn description(&self) -> &str {
                $desc
            }
            fn parameters(&self) -> serde_json::Value {
                $params
            }
            fn supports_sync(&self) -> bool {
                true
            }
            async fn execute(
                &self,
                _args: serde_json::Value,
                _id: ToolCallId,
                _call_id: Option<ProviderCallId>,
                _context: &ToolContext<ChannelSender>,
            ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                Ok(())
            }
            async fn execute_synchronous(
                &self,
                args: &serde_json::Value,
                id: &ToolCallId<str>,
                _call_id: Option<&ProviderCallId<str>>,
                context: &ToolContext<ChannelSender>,
            ) -> Option<ToolResult> {
                // Worker runtime gate (P1 §2.3.3), before any approval:
                // root threads (unknown thread ids included) skip gating
                // and counting entirely. Mutating worker calls are refused
                // here with no approver call; read-only worker calls bump
                // the persisted counter and then face the budget gate.
                let is_worker = self
                    .0
                    .db
                    .is_worker_thread(context.group_id.as_str())
                    .unwrap_or(true); // fail closed on store error
                if is_worker {
                    let tool_calls_after_increment = if $mutating {
                        0
                    } else {
                        self.0
                            .db
                            .bump_tool_calls(context.group_id.as_str())
                            .unwrap_or_else(|_| self.0.child_max_tool_calls.saturating_add(1))
                    };
                    if let Some(gate_error) = worker_gate_error(
                        is_worker,
                        $mutating,
                        tool_calls_after_increment,
                        self.0.child_max_tool_calls,
                    ) {
                        return Some(result(id, gate_error));
                    }
                }
                if $mutating
                    && !self.0.approve_bound(
                        $tool_name,
                        args,
                        context.group_id.as_str(),
                        id.as_str(),
                    )
                {
                    return Some(result(
                        id,
                        format!("Error: user denied {} tool execution", $tool_name),
                    ));
                }
                let cloned_args = args.clone();
                let tools = self.0.clone_shallow();
                let text = tokio::task::spawn_blocking(move || tools.$method(&cloned_args))
                    .await
                    .unwrap_or_else(|_| "Error: tool task panicked".to_string());
                Some(result(id, text))
            }
        }
    };
}

impl LocalTools {
    fn clone_shallow(&self) -> LocalTools {
        LocalTools {
            workspace: self.workspace.clone(),
            approver: self.approver.clone(),
            db: self.db.clone(),
            child_max_tool_calls: self.child_max_tool_calls,
        }
    }
}

sync_impl!(
    ReadTool,
    "read",
    "Read a text file inside the workspace. Returns line-numbered content.",
    serde_json::json!({"type":"object","properties":{"path":{"type":"string","description":"File path relative to workspace"},"max_lines":{"type":"integer"}},"required":["path"]}),
    do_read,
    false
);
sync_impl!(
    ListTool,
    "list",
    "List files in the workspace (recursive, bounded).",
    serde_json::json!({"type":"object","properties":{"path":{"type":"string"},"max_depth":{"type":"integer"}}}),
    do_list,
    false
);
sync_impl!(
    SearchTool,
    "search",
    "Search workspace text files for a literal string. Returns file:line matches.",
    serde_json::json!({"type":"object","properties":{"query":{"type":"string"},"path":{"type":"string"}},"required":["query"]}),
    do_search,
    false
);
sync_impl!(
    WriteTool,
    "write",
    "Write a text file inside the workspace (creates parent dirs). Requires approval.",
    serde_json::json!({"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}),
    do_write,
    true
);
sync_impl!(EditTool, "edit",
    "Replace exactly one occurrence of old_string with new_string in a workspace file. Requires approval.",
    serde_json::json!({"type":"object","properties":{"path":{"type":"string"},"old_string":{"type":"string"},"new_string":{"type":"string"}},"required":["path","old_string","new_string"]}),
    do_edit, true);
sync_impl!(ShellTool, "shell",
    "Run a shell command in the workspace with a timeout. Requires approval. Only allowlisted environment variables are inherited (see EMBER_SHELL_ENV_ALLOW).",
    serde_json::json!({"type":"object","properties":{"command":{"type":"string"},"cwd":{"type":"string"},"timeout_secs":{"type":"integer"}},"required":["command"]}),
    do_shell, true);

pub fn local_tools(
    workspace: Arc<Workspace>,
    approver: Arc<dyn Approver>,
    db: Db,
    child_max_tool_calls: u64,
) -> Vec<Box<dyn Tool<ChannelSender>>> {
    let mk = || LocalTools {
        workspace: workspace.clone(),
        approver: approver.clone(),
        db: db.clone(),
        child_max_tool_calls,
    };
    vec![
        Box::new(ReadTool(mk())) as Box<dyn Tool<ChannelSender>>,
        Box::new(ListTool(mk())),
        Box::new(SearchTool(mk())),
        Box::new(WriteTool(mk())),
        Box::new(EditTool(mk())),
        Box::new(ShellTool(mk())),
    ]
}

/// Read-only tool set for worker (child) threads: `read`, `list`,
/// `search` only (P1 §2.3.1). The runtime gate in `execute_synchronous`
/// still backstops these tools (budget counting and scope errors) for
/// threads resolved against a cached full tool list.
pub fn worker_tools(
    workspace: Arc<Workspace>,
    approver: Arc<dyn Approver>,
    db: Db,
    child_max_tool_calls: u64,
) -> Vec<Box<dyn Tool<ChannelSender>>> {
    let mk = || LocalTools {
        workspace: workspace.clone(),
        approver: approver.clone(),
        db: db.clone(),
        child_max_tool_calls,
    };
    vec![
        Box::new(ReadTool(mk())) as Box<dyn Tool<ChannelSender>>,
        Box::new(ListTool(mk())),
        Box::new(SearchTool(mk())),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approver::{Decision, FixedApprover};

    fn tools(dir: &Path) -> LocalTools {
        LocalTools {
            workspace: Arc::new(Workspace::new(dir.to_path_buf())),
            approver: Arc::new(FixedApprover(Decision::Allow)),
            db: Db::open(&dir.join("ember-local-test.db")).expect("open test db"),
            child_max_tool_calls: 40,
        }
    }

    #[test]
    fn worker_gate_root_mutating_none() {
        assert_eq!(worker_gate_error(false, true, 1, 40), None);
    }

    #[test]
    fn worker_gate_root_read_none() {
        assert_eq!(worker_gate_error(false, false, 1, 40), None);
        // Root threads skip counting entirely, so even a huge count/cap 0 is fine.
        assert_eq!(worker_gate_error(false, false, 999, 0), None);
    }

    #[test]
    fn worker_gate_worker_mutating_scope_error() {
        let err = worker_gate_error(true, true, 0, 40).expect("scope error");
        assert!(
            err.starts_with("Error: worker threads are read-only"),
            "{err}"
        );
    }

    #[test]
    fn worker_gate_worker_read_under_cap_none() {
        assert_eq!(worker_gate_error(true, false, 1, 40), None);
        // Exactly at the cap is still allowed.
        assert_eq!(worker_gate_error(true, false, 40, 40), None);
    }

    #[test]
    fn worker_gate_worker_read_over_cap_budget_error() {
        let err = worker_gate_error(true, false, 41, 40).expect("budget error");
        assert!(
            err.starts_with("Error: worker tool-call budget exceeded"),
            "{err}"
        );
    }

    #[test]
    fn worker_gate_worker_read_cap_zero_budget_error() {
        // Cap 0 means zero reads allowed: the first read errors.
        let err = worker_gate_error(true, false, 1, 0).expect("budget error");
        assert!(
            err.starts_with("Error: worker tool-call budget exceeded"),
            "{err}"
        );
    }

    #[test]
    fn read_write_edit_search_roundtrip_and_escape_rejected() {
        let dir = tempfile::tempdir().expect("td");
        let t = tools(dir.path());
        let w = t.do_write(
            &serde_json::json!({"path":"a/b.txt","content":"hello ember\nsecond line\n"}),
        );
        assert!(w.starts_with("Wrote"), "{w}");
        let r = t.do_read(&serde_json::json!({"path":"a/b.txt"}));
        assert!(r.contains("hello ember"), "{r}");
        let e = t.do_edit(
            &serde_json::json!({"path":"a/b.txt","old_string":"second","new_string":"third"}),
        );
        assert!(e.starts_with("Edited"), "{e}");
        let s = t.do_search(&serde_json::json!({"query":"third"}));
        assert!(s.contains("b.txt:2"), "{s}");
        let escape = t.do_read(&serde_json::json!({"path":"../outside.txt"}));
        assert!(escape.starts_with("Error:"), "{escape}");
        let abs_escape =
            t.do_write(&serde_json::json!({"path":"/tmp/ember-escape.txt","content":"x"}));
        assert!(abs_escape.starts_with("Error:"), "{abs_escape}");
    }

    #[cfg(unix)]
    fn pid_is_alive(pid: i32) -> bool {
        crate::sys::process::probe_pid(pid)
    }

    #[cfg(unix)]
    fn read_pid_file(path: &Path) -> i32 {
        let content = std::fs::read_to_string(path).expect("pid file written");
        content
            .trim()
            .parse::<i32>()
            .expect("pid file parses as pid")
    }

    #[cfg(unix)]
    fn assert_pid_dead(pid: i32, what: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if !pid_is_alive(pid) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            !pid_is_alive(pid),
            "{what} pid {pid} still alive (kill(pid,0) did not report ESRCH)"
        );
    }

    /// T00 Q10 branch coverage: error/edge paths of the sync tools.
    #[test]
    fn tool_edge_paths() {
        let dir = tempfile::tempdir().expect("td");
        let t = tools(dir.path());
        // Missing/invalid args per tool.
        assert!(t.do_read(&serde_json::json!({})).starts_with("Error:"));
        assert!(t
            .do_write(&serde_json::json!({"path": "x"}))
            .starts_with("Error:"));
        assert!(t
            .do_edit(&serde_json::json!({"path": "x", "old_string": "a"}))
            .starts_with("Error:"));
        assert!(t.do_shell(&serde_json::json!({})).starts_with("Error:"));
        // Read with max_lines truncation note.
        let long = (0..5)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(t
            .do_write(&serde_json::json!({"path": "many.txt", "content": long}))
            .starts_with("Wrote"));
        let r = t.do_read(&serde_json::json!({"path": "many.txt", "max_lines": 2}));
        assert!(r.contains("more lines"), "{r}");
        // Edit must occur exactly once (0 and 2 occurrences both refuse).
        let e0 = t.do_edit(
            &serde_json::json!({"path": "many.txt", "old_string": "absent", "new_string": "x"}),
        );
        assert!(e0.contains("exactly once"), "{e0}");
        assert!(t
            .do_write(&serde_json::json!({"path": "dup.txt", "content": "aa aa"}))
            .starts_with("Wrote"));
        let e2 = t.do_edit(
            &serde_json::json!({"path": "dup.txt", "old_string": "aa", "new_string": "b"}),
        );
        assert!(e2.contains("exactly once"), "{e2}");
        // Edit on a missing file errors by name.
        let em = t.do_edit(
            &serde_json::json!({"path": "nope.txt", "old_string": "a", "new_string": "b"}),
        );
        assert!(em.starts_with("Error:"), "{em}");
        // List: missing path, existing file, empty dir, populated dir.
        assert!(t
            .do_list(&serde_json::json!({"path": "missing"}))
            .starts_with("Error:"));
        assert!(t
            .do_list(&serde_json::json!({"path": "many.txt"}))
            .contains("many.txt"));
        std::fs::create_dir_all(dir.path().join("empty")).expect("empty dir");
        assert_eq!(
            t.do_list(&serde_json::json!({"path": "empty"})),
            "(empty directory)"
        );
        let l = t.do_list(&serde_json::json!({}));
        assert!(l.contains("many.txt"), "{l}");
        // Search: no matches, .git skipped.
        assert!(t
            .do_search(&serde_json::json!({"query": "zzz-no-hit"}))
            .starts_with("No matches"));
        std::fs::create_dir_all(dir.path().join(".git")).expect("git dir");
        std::fs::write(dir.path().join(".git/hidden.txt"), "needle-in-git").expect("git file");
        let s = t.do_search(&serde_json::json!({"query": "needle-in-git"}));
        assert!(s.starts_with("No matches"), ".git must be skipped: {s}");
        // Shell: cwd escape refused before spawn.
        let c = t.do_shell(&serde_json::json!({"command": "echo hi", "cwd": "../outside"}));
        assert!(c.starts_with("Error:"), "{c}");
    }

    #[test]
    fn shell_normal_command_returns_exit_code_0() {
        let dir = tempfile::tempdir().expect("td");
        let t = tools(dir.path());
        let out = t.do_shell(&serde_json::json!({"command": "echo hello-ember"}));
        assert!(out.starts_with("exit_code=0"), "{out}");
        assert!(out.contains("hello-ember"), "{out}");
    }

    /// T00 Q6: a non-allowlisted variable (even one a denylist would
    /// have missed, like `EMBER_Q6_TEST_SECRET`) is invisible to the
    /// shell child; an `EMBER_SHELL_ENV_ALLOW`-listed one is not.
    #[test]
    fn shell_env_allowlist_hides_unlisted_and_passes_listed() {
        let dir = tempfile::tempdir().expect("td");
        let t = tools(dir.path());
        // Test-env mutation: names are unique to this test.
        std::env::set_var("EMBER_Q6_TEST_SECRET", "must-not-leak");
        std::env::set_var("EMBER_Q6_TEST_ALLOWED", "visible-value");
        std::env::remove_var("EMBER_SHELL_ENV_ALLOW");
        let out = t.do_shell(&serde_json::json!({"command":
            "echo \"secret=${EMBER_Q6_TEST_SECRET:-unset} allowed=${EMBER_Q6_TEST_ALLOWED:-unset} pathset=${PATH:+yes}\""}));
        assert!(out.contains("secret=unset"), "{out}");
        assert!(out.contains("allowed=unset"), "{out}");
        assert!(out.contains("pathset=yes"), "{out}");
        assert!(!out.contains("must-not-leak"), "{out}");

        std::env::set_var("EMBER_SHELL_ENV_ALLOW", "EMBER_Q6_TEST_ALLOWED");
        let out = t.do_shell(&serde_json::json!({"command":
            "echo \"secret=${EMBER_Q6_TEST_SECRET:-unset} allowed=${EMBER_Q6_TEST_ALLOWED:-unset}\""}));
        assert!(out.contains("secret=unset"), "{out}");
        assert!(out.contains("allowed=visible-value"), "{out}");

        std::env::remove_var("EMBER_Q6_TEST_SECRET");
        std::env::remove_var("EMBER_Q6_TEST_ALLOWED");
        std::env::remove_var("EMBER_SHELL_ENV_ALLOW");
    }

    #[cfg(unix)]
    #[test]
    fn shell_timeout_kills_leader() {
        let dir = tempfile::tempdir().expect("td");
        let t = tools(dir.path());
        let start = std::time::Instant::now();
        let out = t.do_shell(
            &serde_json::json!({"command": "echo $$ > pid.txt; sleep 30", "timeout_secs": 1}),
        );
        let elapsed = start.elapsed();
        assert!(out.contains("timed out"), "{out}");
        assert!(out.contains("process group was terminated"), "{out}");
        assert!(!out.contains("may still be running"), "{out}");
        assert!(elapsed < Duration::from_secs(15), "took {elapsed:?}: {out}");
        let pid = read_pid_file(&dir.path().join("pid.txt"));
        assert_pid_dead(pid, "leader");
    }

    #[cfg(unix)]
    #[test]
    fn shell_timeout_kills_grandchild() {
        let dir = tempfile::tempdir().expect("td");
        let t = tools(dir.path());
        let start = std::time::Instant::now();
        let out = t.do_shell(
            &serde_json::json!({"command": "sleep 30 & echo $! > grandchild_pid.txt; echo $$ > pid.txt; wait", "timeout_secs": 1}),
        );
        let elapsed = start.elapsed();
        assert!(out.contains("timed out"), "{out}");
        assert!(out.contains("process group was terminated"), "{out}");
        assert!(!out.contains("may still be running"), "{out}");
        assert!(elapsed < Duration::from_secs(15), "took {elapsed:?}: {out}");
        let leader = read_pid_file(&dir.path().join("pid.txt"));
        let grandchild = read_pid_file(&dir.path().join("grandchild_pid.txt"));
        assert_ne!(leader, grandchild);
        assert_pid_dead(leader, "leader");
        assert_pid_dead(grandchild, "grandchild");
    }
}
