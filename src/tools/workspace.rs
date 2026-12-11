//! Workspace confinement anchor (moved verbatim from
//! `tools/local.rs`): canonical root, kernel-style
//! `resolve_inside`, and confined-I/O helpers over a pinned
//! `cap-std` root handle.

use crate::tools::errors::WorkspacePathError;
use std::path::{Component, Path, PathBuf};
#[cfg(test)]
use std::sync::Arc;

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
    pub(crate) fn confine(&self, path: &str) -> Result<(PathBuf, PathBuf), WorkspacePathError> {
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
pub(crate) fn join_rel(parent: &Path, name: &std::ffi::OsStr) -> PathBuf {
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
pub(crate) fn confined_metadata(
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
