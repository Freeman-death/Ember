//! Synchronous local coding tools: read, list, search, write, edit, shell.
//!
//! Safeguards for v1 (permissions/isolation are designed to grow more
//! sophisticated without changing tool shapes):
//! * every path is confined to the workspace root (symlinks resolved on the
//!   existing prefix; `..` escapes rejected), and — since T00b B3 — the
//!   file tools' actual I/O goes through a `cap_std::fs::Dir` handle opened
//!   on the workspace root, so the check and the open cannot be raced by
//!   swapping a component for an escaping symlink in between
//!   (`resolve_inside` is retained for display/approval text only),
//! * write/edit/shell require approval through the shared `Approver`,
//! * shell children inherit only an allowlisted environment
//!   (`crate::sys::env`; extra names via `EMBER_SHELL_ENV_ALLOW`),
//! * outputs are truncated, shell runs time out.

use crate::approver::{Approver, Decision};
use crate::store::Db;
use crate::tools::errors::WorkspacePathError;
use async_trait::async_trait;
use infinity_agent_core::system::local::ChannelSender;
use infinity_agent_core::tools::{Tool, ToolContext};
use infinity_provider_protocol::message::{Text, ToolResult, ToolResultContent};
use rap_protocol::{ProviderCallId, ToolCallId};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Workspace confinement anchor for the local file tools.
///
/// Holds the canonical workspace root plus (when it could be opened at
/// construction) a `cap_std::fs::Dir` handle on that root directory.
/// Pinning the root inode in an open handle means later path swaps of
/// the root itself cannot silently re-anchor the workspace; individual
/// operations clone the handle and traverse from it, so a component
/// swapped for an escaping symlink between the `resolve_inside` check
/// and the open is rejected by `cap-std` at open time.
pub struct Workspace {
    pub root: PathBuf,
    /// Root directory handle opened by [`Workspace::new`], if the root
    /// existed and could be opened then.
    dir: Option<cap_std::fs::Dir>,
    /// The `root` value `dir` was opened for; guards the (pathological)
    /// case of the public `root` field being mutated after construction.
    dir_for_root: Option<PathBuf>,
    #[cfg(test)]
    after_resolve_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Workspace {
    pub fn new(root: PathBuf) -> Self {
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        let dir = cap_std::fs::Dir::open_ambient_dir(&root, cap_std::ambient_authority()).ok();
        let dir_for_root = dir.as_ref().map(|_| root.clone());
        Self {
            root,
            dir,
            dir_for_root,
            #[cfg(test)]
            after_resolve_hook: None,
        }
    }

    /// A handle on the workspace root directory for confined I/O.
    ///
    /// Returns a clone of the handle pinned at construction when
    /// available, otherwise opens the (canonical) root on demand.
    /// All file-tool access goes through this handle — never through
    /// resolved absolute paths — so `cap-std` revalidates confinement
    /// at open time.
    pub fn root_dir(&self) -> Result<cap_std::fs::Dir, WorkspacePathError> {
        let open_err = |e: std::io::Error| WorkspacePathError::root_open(&e);
        if self.dir_for_root.as_ref() == Some(&self.root) {
            if let Some(dir) = &self.dir {
                return dir.try_clone().map_err(open_err);
            }
        }
        cap_std::fs::Dir::open_ambient_dir(&self.root, cap_std::ambient_authority())
            .map_err(open_err)
    }

    /// Resolve `path` for confined I/O, returning `(display, relative)`.
    ///
    /// `display` is the `resolve_inside` result, used only for messages.
    /// `relative` is that result made relative to the workspace root
    /// (`.` for the root itself) and is the only form ever handed to I/O —
    /// and then only relative to the [`Workspace::root_dir`] handle,
    /// which revalidates confinement when opening. The resolved absolute
    /// path is never opened through ambient authority.
    fn confine(&self, path: &str) -> Result<(PathBuf, PathBuf), WorkspacePathError> {
        let resolved = self.resolve_inside(path)?;
        self.run_after_resolve_hook();
        let root_canon = std::fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
        let rel = resolved
            .strip_prefix(&root_canon)
            .map_err(|_| WorkspacePathError::escapes_workspace(path))?;
        let rel = if rel.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            rel.to_path_buf()
        };
        Ok((resolved, rel))
    }

    /// The root-relative path for confined I/O on `path` (`.` for the
    /// workspace root). Pair with [`Workspace::root_dir`]; never join
    /// the result onto `root` and open it via `std::fs` — that would
    /// reintroduce the check-then-open race this exists to close.
    pub fn confined_relative_path(&self, path: &str) -> Result<PathBuf, WorkspacePathError> {
        Ok(self.confine(path)?.1)
    }

    #[cfg(test)]
    fn run_after_resolve_hook(&self) {
        if let Some(hook) = &self.after_resolve_hook {
            hook();
        }
    }

    #[cfg(not(test))]
    fn run_after_resolve_hook(&self) {}

    /// Test-only hook fired inside `confine` after `resolve_inside` has
    /// succeeded and before any I/O opens the path, so tests can swap a
    /// directory for an escaping symlink deterministically in the
    /// resolve/open window.
    #[cfg(test)]
    pub(crate) fn set_after_resolve_hook_for_test(&mut self, hook: Arc<dyn Fn() + Send + Sync>) {
        self.after_resolve_hook = Some(hook);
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
    ///
    /// Since T00b B3 this is a display/approval-text helper only: its
    /// result must not be opened via ambient paths. I/O uses
    /// [`Workspace::confine`] + [`Workspace::root_dir`] instead.
    pub fn resolve_inside(&self, path: &str) -> Result<PathBuf, WorkspacePathError> {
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
                                return Err(WorkspacePathError::too_many_symlinks(path));
                            }
                            let target = std::fs::read_link(&next)
                                .map_err(|e| WorkspacePathError::resolve_symlink(path, &e))?;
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
            Err(WorkspacePathError::escapes_workspace(path))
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

/// Join a name onto a root-relative path without producing a `./` prefix
/// for the workspace root itself, keeping displayed paths identical to
/// the pre-B3 `strip_prefix(root)` rendering.
fn join_rel(parent: &Path, name: &std::ffi::OsStr) -> PathBuf {
    if parent == Path::new(".") {
        PathBuf::from(name)
    } else {
        parent.join(name)
    }
}

/// Metadata for a root-relative path through the `Dir` handle, returning
/// the effective I/O path alongside it.
///
/// `cap-std` refuses absolute symlinks even when their target is inside
/// the workspace, whereas the pre-B3 tools followed them during
/// list/search walks. For those entries, fall back to the canonical
/// confined relative path (via `confine`/`resolve_inside`, display
/// path only) and stat *that* through the handle — the actual I/O
/// still traverses from the root handle, so a swap racing the fallback
/// resolution is revalidated (and refused if escaping) at open time.
/// Escaping links yield `None` from both routes.
fn confined_metadata(
    dir: &cap_std::fs::Dir,
    ws: &Workspace,
    io_rel: &Path,
    display_rel: &Path,
) -> Option<(PathBuf, cap_std::fs::Metadata)> {
    if let Ok(md) = dir.metadata(io_rel) {
        return Some((io_rel.to_path_buf(), md));
    }
    let (_, canon) = ws.confine(&display_rel.to_string_lossy()).ok()?;
    let md = dir.metadata(&canon).ok()?;
    Some((canon, md))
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
use crate::sys::process::terminate_process_group;

/// Try each shell candidate in order and return the spawned child.
///
/// A `NotFound` spawn error (candidate binary absent) records the
/// error and falls through to the next candidate; any other spawn
/// error is returned immediately without trying further candidates.
/// If every candidate is missing, the last `NotFound` error is
/// returned; an empty candidate list yields "no shell candidate
/// available". Extracted from `do_shell` so the fallback/error
/// branches are unit-testable with fault-injected candidate lists
/// (production always passes zsh/bash/sh).
fn spawn_shell_child(
    candidates: &[&str],
    command: &str,
    cwd: &Path,
) -> std::io::Result<std::process::Child> {
    let mut last_err: Option<std::io::Error> = None;
    for shell in candidates {
        let mut cmd = Command::new(shell);
        cmd.arg("-lc").arg(command).current_dir(cwd);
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
            Ok(child) => return Ok(child),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                last_err = Some(e);
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("no shell candidate available")))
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
        let (resolved, rel) = match self.workspace.confine(path) {
            Ok(p) => p,
            Err(e) => return format!("Error: {e}"),
        };
        let dir = match self.workspace.root_dir() {
            Ok(d) => d,
            Err(e) => return format!("Error: cannot read {}: {e}", resolved.display()),
        };
        match dir.read_to_string(&rel) {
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
        let (resolved, rel) = match self.workspace.confine(path) {
            Ok(p) => p,
            Err(e) => return format!("Error: {e}"),
        };
        let dir = match self.workspace.root_dir() {
            Ok(d) => d,
            Err(e) => return format!("Error: {e}"),
        };
        let depth_limit = args.get("max_depth").and_then(|v| v.as_u64()).unwrap_or(3) as usize;
        let mut out = Vec::new();
        // `dir_rel` is walked relative to the root handle; `prefix` is the
        // matching display path relative to the workspace root (empty for
        // the root itself). `metadata` follows symlinks but confined by
        // `cap-std`, so an escaping symlink is listed by name only and
        // never descended into, while an in-workspace symlink to a
        // directory is descended into exactly as before.
        fn walk(
            ws: &Workspace,
            dir: &cap_std::fs::Dir,
            dir_rel: &Path,
            prefix: &Path,
            depth: usize,
            limit: usize,
            out: &mut Vec<String>,
        ) {
            if depth > limit || out.len() > 1000 {
                return;
            }
            let Ok(entries) = dir.read_dir(dir_rel) else {
                return;
            };
            let mut names: Vec<std::ffi::OsString> = entries
                .filter_map(|e| e.ok().map(|e| e.file_name()))
                .collect();
            names.sort();
            for name in names {
                let item_rel = join_rel(dir_rel, &name);
                let display_rel = join_rel(prefix, &name);
                let rel_str = display_rel.display().to_string();
                // `confined_metadata` also follows absolute in-workspace
                // symlinks (via the canonical confined path), preserving
                // the pre-B3 walk; escaping links are listed by name only.
                match confined_metadata(dir, ws, &item_rel, &display_rel) {
                    Some((effective_rel, md)) if md.is_dir() => {
                        out.push(format!("{rel_str}/"));
                        walk(ws, dir, &effective_rel, &display_rel, depth + 1, limit, out);
                    }
                    _ => out.push(rel_str),
                }
            }
        }
        match dir.metadata(&rel) {
            Ok(md) if md.is_dir() => {
                let prefix = if rel == Path::new(".") {
                    PathBuf::new()
                } else {
                    rel.clone()
                };
                walk(
                    &self.workspace,
                    &dir,
                    &rel,
                    &prefix,
                    0,
                    depth_limit,
                    &mut out,
                );
                if out.is_empty() {
                    "(empty directory)".into()
                } else {
                    out.join("\n")
                }
            }
            Ok(_) => resolved.display().to_string(),
            Err(_) => format!("Error: {} does not exist", resolved.display()),
        }
    }

    fn do_search(&self, args: &serde_json::Value) -> String {
        let Some(query) = arg_str(args, "query") else {
            return "Error: search requires string arg 'query'".into();
        };
        let path = arg_str(args, "path").unwrap_or(".");
        let (_resolved, rel) = match self.workspace.confine(path) {
            Ok(p) => p,
            Err(e) => return format!("Error: {e}"),
        };
        let dir = match self.workspace.root_dir() {
            Ok(d) => d,
            Err(e) => return format!("Error: {e}"),
        };
        let mut hits = Vec::new();
        // Stack of `(io_rel, display_rel)` root-relative pairs, walked
        // through the root handle. `metadata`/`read_to_string` on the
        // handle follow symlinks only while they stay inside the
        // workspace, so nested escaping symlinks are neither descended
        // into nor searched; `confined_metadata` additionally follows
        // absolute in-workspace symlinks via their canonical confined
        // path, as the pre-B3 walk did, while hits are still reported
        // under the lexical display path.
        let mut stack = vec![(rel.clone(), rel)];
        let mut visited_files = 0usize;
        while let Some((current_io, current_display)) = stack.pop() {
            if hits.len() > 200 || visited_files > 5000 {
                break;
            }
            let Some((effective, md)) =
                confined_metadata(&dir, &self.workspace, &current_io, &current_display)
            else {
                continue;
            };
            if md.is_dir() {
                if let Ok(entries) = dir.read_dir(&effective) {
                    for entry in entries.flatten() {
                        let name_os = entry.file_name();
                        let p_io = join_rel(&effective, &name_os);
                        let p_display = join_rel(&current_display, &name_os);
                        let name = name_os.to_str().unwrap_or("");
                        let child_is_dir =
                            confined_metadata(&dir, &self.workspace, &p_io, &p_display)
                                .map(|(_, m)| m.is_dir())
                                .unwrap_or(false);
                        if child_is_dir
                            && (name == ".git" || name == "target" || name == "node_modules")
                        {
                            continue;
                        }
                        stack.push((p_io, p_display));
                    }
                }
            } else if md.is_file() {
                visited_files += 1;
                if let Ok(content) = dir.read_to_string(&effective) {
                    if content.len() > 1_000_000 {
                        continue;
                    }
                    for (i, line) in content.lines().enumerate() {
                        if line.contains(query) {
                            hits.push(format!(
                                "{}:{}: {}",
                                current_display.display(),
                                i + 1,
                                truncate(line.trim(), 300)
                            ));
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
        let (resolved, rel) = match self.workspace.confine(path) {
            Ok(p) => p,
            Err(e) => return format!("Error: {e}"),
        };
        let dir = match self.workspace.root_dir() {
            Ok(d) => d,
            Err(e) => return format!("Error: cannot write {}: {e}", resolved.display()),
        };
        if let Some(parent) = rel.parent() {
            if !parent.as_os_str().is_empty() && parent != Path::new(".") {
                if let Err(e) = dir.create_dir_all(parent) {
                    return format!("Error: cannot create parent dir: {e}");
                }
            }
        }
        match dir.write(&rel, content.as_bytes()) {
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
        let (resolved, rel) = match self.workspace.confine(path) {
            Ok(p) => p,
            Err(e) => return format!("Error: {e}"),
        };
        let dir = match self.workspace.root_dir() {
            Ok(d) => d,
            Err(e) => return format!("Error: cannot read {}: {e}", resolved.display()),
        };
        let content = match dir.read_to_string(&rel) {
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
        match dir.write(&rel, updated.as_bytes()) {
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
            let child = match spawn_shell_child(&SHELL_CANDIDATES, &command_owned, &cwd_owned) {
                Ok(child) => child,
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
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
    workspace: &Arc<Workspace>,
    approver: &Arc<dyn Approver>,
    db: &Db,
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
    workspace: &Arc<Workspace>,
    approver: &Arc<dyn Approver>,
    db: &Db,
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
#[path = "local_tests.rs"]
mod tests;
