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
