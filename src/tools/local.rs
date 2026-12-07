//! Synchronous local coding tools: read, list, search, write, edit, shell.
//!
//! Safeguards for v1 (permissions/isolation are designed to grow more
//! sophisticated without changing tool shapes):
//! * every path is confined to the workspace root (symlinks resolved on the
//!   existing prefix; `..` escapes rejected),
//! * write/edit/shell require approval through the shared `Approver`,
//! * shell children do not inherit secret-looking environment variables,
//! * outputs are truncated, shell runs time out.

use crate::approver::{Approver, Decision};
use async_trait::async_trait;
use infinity_agent_core::system::local::ChannelSender;
use infinity_agent_core::tools::{Tool, ToolContext};
use infinity_provider_protocol::message::{Text, ToolResult, ToolResultContent};
use rap_protocol::{ProviderCallId, ToolCallId};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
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
    /// result stays inside the workspace. For not-yet-existing files the
    /// parent is canonicalized and the final component appended.
    pub fn resolve_inside(&self, path: &str) -> Result<PathBuf, String> {
        let raw = Path::new(path);
        let joined = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            self.root.join(raw)
        };
        let resolved = resolve_lexically(&joined);
        let mut existing = resolved.clone();
        while !existing.exists() {
            existing = existing
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| PathBuf::from("/"));
            if existing.exists() {
                break;
            }
        }
        let canon_existing = std::fs::canonicalize(&existing).unwrap_or(existing);
        let suffix = resolved.strip_prefix(&canon_existing).unwrap_or(&resolved);
        // Rebuild: canonical existing prefix + remaining suffix components.
        let mut candidate = canon_existing;
        for comp in suffix.components() {
            candidate.push(comp.as_os_str());
        }
        let candidate = resolve_lexically(&candidate);
        if candidate == self.root || candidate.starts_with(&self.root) {
            Ok(candidate)
        } else {
            Err(format!(
                "path '{path}' escapes workspace {}",
                self.root.display()
            ))
        }
    }
}

fn resolve_lexically(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else if out.is_absolute() {
        out
    } else {
        PathBuf::from(".").join(out)
    }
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

pub struct LocalTools {
    pub workspace: Arc<Workspace>,
    pub approver: Arc<dyn Approver>,
}

impl LocalTools {
    fn approve(&self, tool: &str, args: &serde_json::Value) -> bool {
        let summary = format!("{tool} {}", serde_json::to_string(args).unwrap_or_default());
        matches!(self.approver.approve(tool, &summary), Decision::Allow)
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
        let (tx, rx) = std::sync::mpsc::channel();
        let command_owned = command.to_string();
        let cwd_owned = cwd.clone();
        let handle = std::thread::spawn(move || {
            let mut cmd = Command::new("/bin/zsh");
            cmd.arg("-lc").arg(&command_owned).current_dir(&cwd_owned);
            // Strip secret-looking env vars from the child.
            for (k, _) in std::env::vars_os() {
                let name = k.to_string_lossy().to_uppercase();
                if name.contains("API_KEY")
                    || name.contains("SECRET")
                    || name.contains("TOKEN")
                    || name.contains("PASSWORD")
                {
                    cmd.env_remove(&k);
                }
            }
            cmd.stdin(Stdio::null());
            let out = cmd.output();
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
                // Timed out: thread keeps running detached; report timeout.
                // (Killing the process group is a v2 hardening item; noted in README.)
                format!("Error: shell command timed out after {timeout_secs}s (child may still be running)")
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
                _context: &ToolContext<ChannelSender>,
            ) -> Option<ToolResult> {
                if $mutating && !self.0.approve($tool_name, args) {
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
    "Run a shell command in the workspace with a timeout. Requires approval. Secret-looking env vars are stripped.",
    serde_json::json!({"type":"object","properties":{"command":{"type":"string"},"cwd":{"type":"string"},"timeout_secs":{"type":"integer"}},"required":["command"]}),
    do_shell, true);

pub fn local_tools(
    workspace: Arc<Workspace>,
    approver: Arc<dyn Approver>,
) -> Vec<Box<dyn Tool<ChannelSender>>> {
    let mk = || LocalTools {
        workspace: workspace.clone(),
        approver: approver.clone(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approver::{Decision, FixedApprover};

    fn tools(dir: &Path) -> LocalTools {
        LocalTools {
            workspace: Arc::new(Workspace::new(dir.to_path_buf())),
            approver: Arc::new(FixedApprover(Decision::Allow)),
        }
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
}
