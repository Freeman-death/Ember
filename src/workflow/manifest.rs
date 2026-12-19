//! Artifact manifest + revision hashing (moved verbatim from
//! workflow.rs, T00 Q5; `sha2` crate since Q3).

use super::{io_with, WorkflowError};
use serde::Serialize;
use std::path::{Path, PathBuf};

// ---- SHA-256 (T00 Q3: `sha2` crate; hand-rolled impl removed) ----

pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(data))
}

// ---- artifact manifest ----

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ManifestEntry {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

/// Sanitized display name for an artifact root: only the final path
/// component, never an absolute path.
fn source_name(root: &Path) -> String {
    root.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "<artifact source>".to_string())
}

/// Path of `path` relative to the artifact root `root` (errors carry
/// only this relative form, never an absolute path).
fn rel_to(root: &Path, path: &Path) -> PathBuf {
    path.strip_prefix(root).unwrap_or(path).to_path_buf()
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), WorkflowError> {
    let mut entries: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(|e| io_with("read artifact directory", &e))? {
        let entry = entry.map_err(|e| io_with("read artifact directory entry", &e))?;
        entries.push(entry.path());
    }
    entries.sort();
    for path in entries {
        let md = std::fs::symlink_metadata(&path)
            .map_err(|e| io_with("read artifact entry metadata", &e))?;
        let ft = md.file_type();
        if ft.is_symlink() {
            return Err(WorkflowError::Symlink {
                path: rel_to(root, &path),
            });
        }
        if ft.is_dir() {
            collect_files(root, &path, out)?;
        } else if ft.is_file() {
            out.push(path);
        } else {
            return Err(WorkflowError::NonRegularFile {
                path: rel_to(root, &path),
            });
        }
    }
    Ok(())
}

/// Compute the sorted manifest of a directory tree. Rejects symlinks,
/// non-regular files, and empty trees; relative paths only.
pub fn compute_manifest(root: &Path) -> Result<Vec<ManifestEntry>, WorkflowError> {
    if !root.is_dir() {
        return Err(WorkflowError::SourceNotDirectory {
            source_name: source_name(root),
        });
    }
    let mut files = Vec::new();
    collect_files(root, root, &mut files)?;
    if files.is_empty() {
        return Err(WorkflowError::EmptySourceTree {
            source_name: source_name(root),
        });
    }
    let mut entries = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(root)
            .map_err(|_| WorkflowError::PathEscapesRoot {
                path: PathBuf::from(source_name(&path)),
            })?
            .to_path_buf();
        for component in rel.components() {
            match component {
                std::path::Component::Normal(_) => {}
                _ => {
                    return Err(WorkflowError::UnsafePathComponent { path: rel });
                }
            }
        }
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let bytes = std::fs::read(&path).map_err(|e| io_with("read artifact file", &e))?;
        entries.push(ManifestEntry {
            path: rel_str,
            size: bytes.len() as u64,
            sha256: sha256_hex(&bytes),
        });
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

pub fn revision_hash(entries: &[ManifestEntry]) -> String {
    let mut canonical = String::new();
    for e in entries {
        canonical.push_str(&e.path);
        canonical.push('\0');
        canonical.push_str(&e.size.to_string());
        canonical.push('\0');
        canonical.push_str(&e.sha256);
        canonical.push('\n');
    }
    sha256_hex(canonical.as_bytes())
}

pub(super) fn copy_tree(src: &Path, dst: &Path) -> Result<(), WorkflowError> {
    // Validate (rejects symlinks) before copying anything.
    let _ = compute_manifest(src)?;
    std::fs::create_dir_all(dst).map_err(|e| io_with("create artifact destination", &e))?;
    let mut files = Vec::new();
    collect_files(src, src, &mut files)?;
    for path in files {
        let rel = path
            .strip_prefix(src)
            .map_err(|_| WorkflowError::PathEscapesRoot {
                path: PathBuf::from(source_name(&path)),
            })?;
        let target = dst.join(rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| io_with("create artifact destination", &e))?;
        }
        std::fs::copy(&path, &target).map_err(|e| io_with("copy artifact file", &e))?;
    }
    Ok(())
}

pub(super) fn private_directory() -> tempfile::Builder<'static, 'static> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder
}

/// Materialize only regular files into a private, disposable test directory.
/// Hash the bytes copied, so edits to the stored snapshot cannot silently
/// change what a test certifies.
pub(crate) fn test_workspace(
    snapshot: &Path,
    revision: &str,
) -> std::io::Result<(tempfile::TempDir, cap_std::fs::Dir)> {
    use cap_std::{ambient_authority, fs::Dir};
    let src = Dir::open_ambient_dir(snapshot, ambient_authority())?;
    verified_workspace(&src, revision)
}

/// Only accept one stored leaf beneath the pinned data directory. Never
/// resolve the database path with ambient authority, even for equal bytes.
pub(crate) fn open_snapshot(
    data: &cap_std::fs::Dir,
    base: &Path,
    snapshot: &Path,
) -> std::io::Result<cap_std::fs::Dir> {
    use cap_fs_ext::DirExt;
    let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidData);
    let leaf = snapshot.file_name().ok_or_else(invalid)?;
    if snapshot.parent() != Some(base.join("artifacts").as_path()) {
        return Err(invalid());
    }
    data.open_dir_nofollow("artifacts")?.open_dir_nofollow(leaf)
}

pub(crate) fn verified_workspace(
    src: &cap_std::fs::Dir,
    revision: &str,
) -> std::io::Result<(tempfile::TempDir, cap_std::fs::Dir)> {
    use cap_std::{ambient_authority, fs::Dir};
    let temp = private_directory().tempdir()?;
    let dst = Dir::open_ambient_dir(temp.path(), ambient_authority())?;
    let expected = revision
        .strip_prefix("git:")
        .and_then(|v| v.split_once(':'))
        .map_or(revision, |(_, hash)| hash);
    if revision_hash(&copy_manifest(src, &dst, false, None)?) != expected {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok((temp, dst))
}

pub(super) fn copy_manifest(
    src: &cap_std::fs::Dir,
    dst: &cap_std::fs::Dir,
    git: bool,
    forbidden: Option<&cap_std::fs::Metadata>,
) -> std::io::Result<Vec<ManifestEntry>> {
    use cap_fs_ext::{FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
    use cap_std::fs::OpenOptions;
    use sha2::{Digest, Sha256};
    use std::io::{self, ErrorKind};
    let invalid = || io::Error::from(ErrorKind::InvalidData);
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let destination = dst.dir_metadata()?;
    let mut pending = vec![PathBuf::from(".")];
    let mut manifest = Vec::new();
    while let Some(dir) = pending.pop() {
        if let Some(data) = forbidden {
            let current = src.metadata(&dir)?;
            if [data, &destination]
                .iter()
                .any(|blocked| current.dev() == blocked.dev() && current.ino() == blocked.ino())
            {
                return Err(invalid());
            }
        }
        for entry in src.read_dir(&dir)? {
            let entry = entry?;
            let path = dir.join(entry.file_name());
            let name = path
                .strip_prefix(".")
                .map_err(|_| invalid())?
                .to_str()
                .ok_or_else(invalid)?;
            if name.contains('\\') {
                return Err(invalid());
            }
            if git && name == ".git" {
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file() {
                // Empty directories are absent from the revision manifest.
                dst.create_dir_all(path.parent().ok_or_else(invalid)?)?;
                let mut file = src.open_with(&path, &options)?;
                if !file.metadata()?.is_file() {
                    return Err(invalid());
                }
                let mut copy = dst.create(&path)?;
                let size = io::copy(&mut file, &mut copy)?;
                #[cfg(unix)]
                {
                    use cap_std::fs::{Permissions, PermissionsExt};
                    let mode = file.metadata()?.permissions().mode();
                    copy.set_permissions(Permissions::from_mode(0o600 | (mode & 0o100)))?;
                }
                if forbidden.is_some() {
                    copy.sync_all()?;
                }
                drop(copy);
                let mut hash = Sha256::new();
                io::copy(&mut dst.open(&path)?, &mut hash)?;
                manifest.push(ManifestEntry {
                    path: name.to_owned(),
                    size,
                    sha256: format!("{:x}", hash.finalize()),
                });
            } else {
                return Err(invalid());
            }
        }
    }
    manifest.sort_by(|a, b| a.path.cmp(&b.path));
    if manifest.is_empty() {
        return Err(invalid());
    }
    Ok(manifest)
}
