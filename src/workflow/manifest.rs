//! Artifact manifest + revision hashing (moved verbatim from
//! workflow.rs, T00 Q5; `sha2` crate since Q3).

use super::{werr, WorkflowError};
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

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), WorkflowError> {
    let mut entries: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        entries.push(entry?.path());
    }
    entries.sort();
    for path in entries {
        let md = std::fs::symlink_metadata(&path)?;
        let ft = md.file_type();
        if ft.is_symlink() {
            return Err(werr(format!(
                "artifact tree contains a symlink: {}",
                path.display()
            )));
        }
        if ft.is_dir() {
            collect_files(&path, out)?;
        } else if ft.is_file() {
            out.push(path);
        } else {
            return Err(werr(format!(
                "artifact tree contains a non-regular file: {}",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Compute the sorted manifest of a directory tree. Rejects symlinks,
/// non-regular files, and empty trees; relative paths only.
pub fn compute_manifest(root: &Path) -> Result<Vec<ManifestEntry>, WorkflowError> {
    if !root.is_dir() {
        return Err(werr(format!(
            "artifact source is not a directory: {}",
            root.display()
        )));
    }
    let mut files = Vec::new();
    collect_files(root, &mut files)?;
    if files.is_empty() {
        return Err(werr(format!(
            "artifact source tree is empty: {}",
            root.display()
        )));
    }
    let mut entries = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(root)
            .map_err(|_| werr(format!("path escapes artifact root: {}", path.display())))?
            .to_path_buf();
        for component in rel.components() {
            match component {
                std::path::Component::Normal(_) => {}
                _ => {
                    return Err(werr(format!(
                        "unsafe path component in artifact: {}",
                        path.display()
                    )))
                }
            }
        }
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let bytes = std::fs::read(&path)?;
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
    std::fs::create_dir_all(dst)?;
    let mut files = Vec::new();
    collect_files(src, &mut files)?;
    for path in files {
        let rel = path
            .strip_prefix(src)
            .map_err(|_| werr(format!("path escapes artifact root: {}", path.display())))?;
        let target = dst.join(rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(&path, &target)?;
    }
    Ok(())
}
