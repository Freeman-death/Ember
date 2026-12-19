//! Stream test output to private spool files before publishing a complete log.

use super::errors::io_with;
use super::WorkflowError;
use crate::sys::process::{capture_with_timeout, drain_output};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const STDERR_HEADER: &[u8] = b"\n--- stderr ---\n";

pub(super) fn capture(
    command: &str,
    work_dir: &Path,
    log_dir: &Path,
    first_log_number: usize,
    timeout: Duration,
) -> Result<(i32, PathBuf, String), WorkflowError> {
    let spool = Spool::create(log_dir).map_err(|e| io_with("create evidence log directory", &e))?;
    let result = spool
        .run(command, work_dir, timeout)
        .map_err(|e| io_with("capture evidence log", &e))?;
    spool
        .publish(log_dir, first_log_number, result, timeout)
        .map_err(|e| io_with("write evidence log", &e))
}

struct Spool(PathBuf);

impl Spool {
    fn create(log_dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(log_dir)?;
        let path = log_dir.join(format!(".capture-{}", uuid::Uuid::new_v4()));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path)?;
        Ok(Self(path))
    }

    fn run(
        &self,
        command: &str,
        work_dir: &Path,
        timeout: Duration,
    ) -> io::Result<Option<(i32, Sha256)>> {
        let mut stdout = File::create_new(self.0.join("stdout"))?;
        let mut stderr = File::create_new(self.0.join("stderr"))?;
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(command)
            .current_dir(work_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        super::command::apply_environment(&mut cmd, &[])?;
        #[cfg(unix)]
        crate::sys::process::detach(&mut cmd);
        capture_with_timeout(
            move || cmd.spawn(),
            move |child| {
                let (status, hash, _) = drain_output(
                    child,
                    |pipe| {
                        let mut hash = Sha256::new();
                        append(&mut stdout, &mut hash, pipe)?;
                        Ok(hash)
                    },
                    |mut pipe| io::copy(&mut pipe, &mut stderr),
                )?;
                Ok((status.code().unwrap_or(-1), hash))
            },
            timeout,
        )
    }

    fn publish(
        &self,
        log_dir: &Path,
        first_log_number: usize,
        capture: Option<(i32, Sha256)>,
        timeout: Duration,
    ) -> io::Result<(i32, PathBuf, String)> {
        let (exit, output, hash) = self.prepare(capture, timeout)?;
        let path = publish_link(&self.0.join("stdout"), log_dir, first_log_number, || {
            output.sync_all()?;
            sync_log_ancestors(log_dir)
        })?;
        Ok((exit, path, hash))
    }

    fn prepare(
        &self,
        capture: Option<(i32, Sha256)>,
        timeout: Duration,
    ) -> io::Result<(i32, File, String)> {
        let staged = self.0.join("stdout");
        let stderr = self.0.join("stderr");
        let (exit, output, hash) = match capture {
            Some((exit, mut hash)) => {
                // Keep stdout on its original inode and append stderr in the
                // established on-disk order using bounded buffers.
                let mut output = File::options().append(true).open(&staged)?;
                append(&mut output, &mut hash, STDERR_HEADER)?;
                append(&mut output, &mut hash, File::open(&stderr)?)?;
                fs::remove_file(stderr)?;
                (exit, output, hash)
            }
            None => {
                // A late worker owns only the original descriptors. Unlink
                // both partial captures before staging the timeout diagnosis.
                fs::remove_file(&staged)?;
                fs::remove_file(stderr)?;
                let mut output = File::create_new(&staged)?;
                let mut hash = Sha256::new();
                let secs = timeout.as_secs();
                let diagnostic = format!(
                    "timed out after {secs}s\n\n--- stderr ---\ntimed out after {secs}s (process group was terminated)"
                );
                append(&mut output, &mut hash, diagnostic.as_bytes())?;
                (-1, output, hash)
            }
        };
        Ok((exit, output, format!("{:x}", hash.finalize())))
    }
}

fn publish_link(
    staged: &Path,
    log_dir: &Path,
    first_log_number: usize,
    sync: impl FnOnce() -> io::Result<()>,
) -> io::Result<PathBuf> {
    for number in first_log_number..=usize::MAX {
        let path = log_dir.join(format!("test-{number}.log"));
        match fs::hard_link(staged, &path) {
            Ok(()) => {
                if let Err(error) = sync() {
                    let _ = fs::remove_file(&path);
                    return Err(error);
                }
                return Ok(path);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("evidence log numbers exhausted"))
}

fn sync_log_ancestors(log_dir: &Path) -> io::Result<()> {
    // The final link and the path to it must survive before the evidence
    // row is inserted. Include existing ancestors because a concurrent
    // capture may have created a visible directory that is not durable yet.
    for directory in log_dir.canonicalize()?.ancestors() {
        File::open(directory)?.sync_all()?;
    }
    Ok(())
}

impl Drop for Spool {
    fn drop(&mut self) {
        for name in ["stdout", "stderr"] {
            let _ = fs::remove_file(self.0.join(name));
        }
        let _ = fs::remove_dir(&self.0);
    }
}

fn append(output: &mut File, hash: &mut Sha256, mut source: impl Read) -> io::Result<()> {
    let mut buffer = [0; 8192];
    loop {
        match source.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                output.write_all(&buffer[..n])?;
                hash.update(&buffer[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn log_assembly_keeps_stdout_inode_and_releases_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::create(dir.path()).unwrap();
        let staged = spool.0.join("stdout");
        let stderr = spool.0.join("stderr");
        fs::write(&staged, b"out").unwrap();
        fs::write(&stderr, b"err").unwrap();
        let inode = fs::metadata(&staged).unwrap().ino();
        let mut hash = Sha256::new();
        hash.update(b"out");

        let (exit, output, hash) = spool.prepare(Some((7, hash)), Duration::ZERO).unwrap();
        let expected = b"out\n--- stderr ---\nerr";
        assert_eq!(exit, 7);
        assert_eq!(output.metadata().unwrap().ino(), inode);
        assert_eq!(fs::read(&staged).unwrap(), expected);
        assert_eq!(hash, super::super::sha256_hex(expected));
        assert!(!stderr.exists());
    }

    #[test]
    fn timeout_log_isolated_from_late_spool_writes() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::create(dir.path()).unwrap();
        let staged = spool.0.join("stdout");
        let stderr = spool.0.join("stderr");
        let mut late_output = File::create_new(&staged).unwrap();
        fs::write(&stderr, b"discard").unwrap();

        let (exit, output, hash) = spool.prepare(None, Duration::from_secs(2)).unwrap();
        late_output.write_all(b"late stdout").unwrap();
        let diagnostic = b"timed out after 2s\n\n--- stderr ---\ntimed out after 2s (process group was terminated)";
        assert_eq!(exit, -1);
        assert_ne!(
            output.metadata().unwrap().ino(),
            late_output.metadata().unwrap().ino()
        );
        assert_eq!(fs::read(&staged).unwrap(), diagnostic);
        assert_eq!(hash, super::super::sha256_hex(diagnostic));
        assert!(!stderr.exists());
    }

    #[test]
    fn failed_durability_removes_own_link_and_preserves_earlier_log() {
        let dir = tempfile::tempdir().unwrap();
        let staged = dir.path().join("stdout");
        let earlier = dir.path().join("test-1.log");
        let proposed = dir.path().join("test-2.log");
        fs::write(&staged, b"new evidence").unwrap();
        fs::write(&earlier, b"earlier evidence").unwrap();

        let result = publish_link(&staged, dir.path(), 1, || {
            assert_eq!(fs::read(&proposed).unwrap(), b"new evidence");
            Err(io::Error::other("fixture sync failure"))
        });
        assert_eq!(result.unwrap_err().to_string(), "fixture sync failure");
        assert!(!proposed.exists());
        assert_eq!(fs::read(&earlier).unwrap(), b"earlier evidence");
    }
}
