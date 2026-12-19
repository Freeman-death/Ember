//! Single-instance ownership for `ember daemon` (T01 slice 4, step 1).
//!
//! The daemon is the only writer of queue state (T01 D1), so at most
//! one instance may run per data dir. Liveness is decided by an
//! advisory `flock` on `<data-dir>/ember.lock` ([`crate::sys::process::FileLock`]),
//! never by the file's existence: a crashed daemon leaves the file
//! behind and the kernel still drops the lock, so a restart succeeds.
//! `daemon_state.instance_pid` / `instance_started_at` are maintained
//! alongside purely as informational state for operators and for the
//! clear "who holds it" message.
//!
//! The lock is taken *before* the database is opened, so a second
//! instance cannot race a schema migration or a claim.

use crate::sys::process::FileLock;
use std::path::{Path, PathBuf};

/// Lock file name inside the data dir (card Ops section).
pub const LOCK_FILE_NAME: &str = "ember.lock";

#[derive(Debug)]
pub enum LockError {
    /// Another process holds the flock. `pid` is the best-effort pid
    /// recorded in the file (stale or absent when the holder crashed
    /// before writing it).
    AlreadyRunning { pid: Option<i32> },
    /// The lock file could not be opened or locked.
    Io,
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LockError::AlreadyRunning { pid: Some(pid) } => write!(
                f,
                "another ember daemon is already running for this data dir (pid {pid})"
            ),
            LockError::AlreadyRunning { pid: None } => {
                f.write_str("another ember daemon is already running for this data dir")
            }
            LockError::Io => f.write_str("cannot take the daemon instance lock"),
        }
    }
}

impl std::error::Error for LockError {}

/// Holds the instance lock for as long as it lives.
#[derive(Debug)]
pub struct InstanceLock {
    path: PathBuf,
    _lock: FileLock,
}

impl InstanceLock {
    pub fn path_in(data_dir: &Path) -> PathBuf {
        data_dir.join(LOCK_FILE_NAME)
    }

    /// Take `<data_dir>/ember.lock` for this process, recording `pid`
    /// in the file once the lock is held.
    pub fn acquire(data_dir: &Path, pid: u32) -> Result<InstanceLock, LockError> {
        let path = Self::path_in(data_dir);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|_| LockError::Io)?;
        }
        let lock = match FileLock::try_acquire(&path) {
            Ok(Some(lock)) => lock,
            Ok(None) => {
                return Err(LockError::AlreadyRunning {
                    pid: read_pid_hint(&path),
                })
            }
            Err(_) => return Err(LockError::Io),
        };
        // Informational only: never an authority on liveness.
        let _ = std::fs::write(&path, format!("{pid}\n"));
        Ok(InstanceLock { path, _lock: lock })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Best-effort pid recorded in the lock file; a malformed or empty
/// file (e.g. left by a crashed holder) yields `None`.
fn read_pid_hint(path: &Path) -> Option<i32> {
    let text = std::fs::read_to_string(path).ok()?;
    text.trim().parse::<i32>().ok().filter(|pid| *pid > 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_acquire_is_refused_with_pid_hint_and_drop_frees_it() {
        let td = tempfile::tempdir().expect("tempdir");
        let first = InstanceLock::acquire(td.path(), 4242).expect("first lock");
        assert!(first.path().exists(), "lock file is created on acquire");
        let err = InstanceLock::acquire(td.path(), 4343).expect_err("second must be refused");
        assert!(matches!(err, LockError::AlreadyRunning { .. }), "{err:?}");
        if let LockError::AlreadyRunning { pid } = &err {
            assert_eq!(*pid, Some(4242), "pid hint comes from the holder");
        }
        assert_eq!(
            err.to_string(),
            "another ember daemon is already running for this data dir (pid 4242)"
        );
        drop(first);
        // The stale file remains, but flock (not the file) decides.
        assert!(InstanceLock::path_in(td.path()).exists());
        InstanceLock::acquire(td.path(), 4444).expect("restart must succeed after drop");
    }

    #[test]
    fn malformed_pid_hint_is_reported_as_unknown() {
        let td = tempfile::tempdir().expect("tempdir");
        let holder = InstanceLock::acquire(td.path(), 5555).expect("first lock");
        std::fs::write(InstanceLock::path_in(td.path()), "not-a-pid\n").expect("write hint");
        let err = InstanceLock::acquire(td.path(), 5656).expect_err("second must be refused");
        assert!(matches!(err, LockError::AlreadyRunning { .. }), "{err:?}");
        if let LockError::AlreadyRunning { pid } = &err {
            assert_eq!(*pid, None);
        }
        assert_eq!(
            err.to_string(),
            "another ember daemon is already running for this data dir"
        );
        drop(holder);
    }
}
