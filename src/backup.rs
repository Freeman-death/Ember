//! Consistent SQLite backup / restore for P3 staging data.
//!
//! Backup uses `VACUUM INTO`, which produces a transactionally consistent
//! snapshot file even while the source database is live (WAL included).
//! Restore verifies `PRAGMA integrity_check` on the source backup BEFORE
//! touching the destination, copies to a temporary sibling file, verifies
//! again, then atomically renames into place. Neither operation ever
//! overwrites an existing destination — a backup is never clobbered and a
//! restore never destroys the only copy of live data by accident.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension};

#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    #[error("source database does not exist: {0}")]
    SourceMissing(String),
    #[error("destination already exists, refusing to overwrite: {0}")]
    DestinationExists(String),
    #[error("integrity check failed for {0}: {1}")]
    IntegrityFailed(String, String),
    #[error("io error: {0}")]
    Io(String),
    #[error("sqlite error: {0}")]
    Sqlite(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupInfo {
    pub path: PathBuf,
    pub bytes: u64,
}

fn ensure_parent(path: &Path) -> Result<(), BackupError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| BackupError::Io(e.to_string()))?;
        }
    }
    Ok(())
}

fn integrity_ok(path: &Path) -> Result<(), BackupError> {
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| BackupError::Sqlite(e.to_string()))?;
    let result: Option<String> = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .optional()
        .map_err(|e| BackupError::Sqlite(e.to_string()))?
        .flatten();
    match result.as_deref() {
        Some("ok") => Ok(()),
        other => Err(BackupError::IntegrityFailed(
            path.display().to_string(),
            other.unwrap_or("<no result>").to_string(),
        )),
    }
}

/// Escape a path for a single-quoted SQL string literal.
fn sql_literal(path: &Path) -> String {
    path.to_string_lossy().replace('\'', "''")
}

/// Create a consistent snapshot of `src` at `dst` (must not exist).
pub fn backup_db(src: &Path, dst: &Path) -> Result<BackupInfo, BackupError> {
    if !src.exists() {
        return Err(BackupError::SourceMissing(src.display().to_string()));
    }
    if dst.exists() {
        return Err(BackupError::DestinationExists(dst.display().to_string()));
    }
    ensure_parent(dst)?;
    let conn = Connection::open(src).map_err(|e| BackupError::Sqlite(e.to_string()))?;
    conn.execute_batch(&format!("VACUUM INTO '{}'", sql_literal(dst)))
        .map_err(|e| BackupError::Sqlite(e.to_string()))?;
    drop(conn);
    integrity_ok(dst)?;
    let bytes = std::fs::metadata(dst)
        .map(|m| m.len())
        .map_err(|e| BackupError::Io(e.to_string()))?;
    Ok(BackupInfo {
        path: dst.to_path_buf(),
        bytes,
    })
}

/// Restore a verified backup to `dst` (must not exist). The backup file
/// itself is never modified.
pub fn restore_db(backup: &Path, dst: &Path) -> Result<BackupInfo, BackupError> {
    if !backup.exists() {
        return Err(BackupError::SourceMissing(backup.display().to_string()));
    }
    if dst.exists() {
        return Err(BackupError::DestinationExists(dst.display().to_string()));
    }
    // Verify the backup before touching anything.
    integrity_ok(backup)?;
    ensure_parent(dst)?;
    let tmp = dst.with_extension(format!("restore-tmp-{}", std::process::id()));
    if tmp.exists() {
        std::fs::remove_file(&tmp).map_err(|e| BackupError::Io(e.to_string()))?;
    }
    let result = (|| -> Result<(), BackupError> {
        std::fs::copy(backup, &tmp).map_err(|e| BackupError::Io(e.to_string()))?;
        integrity_ok(&tmp)?;
        if dst.exists() {
            return Err(BackupError::DestinationExists(dst.display().to_string()));
        }
        std::fs::rename(&tmp, dst).map_err(|e| BackupError::Io(e.to_string()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result?;
    integrity_ok(dst)?;
    let bytes = std::fs::metadata(dst)
        .map(|m| m.len())
        .map_err(|e| BackupError::Io(e.to_string()))?;
    Ok(BackupInfo {
        path: dst.to_path_buf(),
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_refuses_overwrite_and_missing_source() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("src.db");
        let conn = Connection::open(&src).expect("open");
        conn.execute_batch("CREATE TABLE t (x TEXT); INSERT INTO t VALUES ('a');")
            .expect("seed");
        drop(conn);
        let dst = dir.path().join("backup.db");
        backup_db(&src, &dst).expect("backup");
        assert!(backup_db(&src, &dst).is_err(), "second backup must refuse");
        assert!(backup_db(&dir.path().join("nope.db"), &dir.path().join("b2.db")).is_err());
    }
}
