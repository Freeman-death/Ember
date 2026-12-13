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

    fn run(&self, command: &str, work_dir: &Path, timeout: Duration) -> io::Result<Option<i32>> {
        let mut stdout = File::create_new(self.0.join("stdout"))?;
        let mut stderr = File::create_new(self.0.join("stderr"))?;
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(command)
            .current_dir(work_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::sys::env::apply_allowlisted_env(&mut cmd);
        #[cfg(unix)]
        crate::sys::process::detach(&mut cmd);
        capture_with_timeout(
            move || cmd.spawn(),
            move |child| {
                let (status, _, _) = drain_output(
                    child,
                    |mut pipe| io::copy(&mut pipe, &mut stdout),
                    |mut pipe| io::copy(&mut pipe, &mut stderr),
                )?;
                Ok(status.code().unwrap_or(-1))
            },
            timeout,
        )
    }

    fn publish(
        &self,
        log_dir: &Path,
        first_log_number: usize,
        exit_code: Option<i32>,
        timeout: Duration,
    ) -> io::Result<(i32, PathBuf, String)> {
        let staged = self.0.join("evidence");
        let mut output = File::create_new(&staged)?;
        let mut hash = Sha256::new();
        if exit_code.is_some() {
            append(&mut output, &mut hash, File::open(self.0.join("stdout"))?)?;
            append(&mut output, &mut hash, STDERR_HEADER)?;
            append(&mut output, &mut hash, File::open(self.0.join("stderr"))?)?;
        } else {
            let secs = timeout.as_secs();
            let diagnostic = format!(
                "timed out after {secs}s\n\n--- stderr ---\ntimed out after {secs}s (process group was terminated)"
            );
            append(&mut output, &mut hash, diagnostic.as_bytes())?;
        }
        output.sync_all()?;
        // Publish a complete log without replacing one from a concurrent
        // capture. The staging file is in the same directory tree.
        for number in first_log_number..=usize::MAX {
            let path = log_dir.join(format!("test-{number}.log"));
            match fs::hard_link(&staged, &path) {
                Ok(()) => {
                    return Ok((
                        exit_code.unwrap_or(-1),
                        path,
                        format!("{:x}", hash.finalize()),
                    ))
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::other("evidence log numbers exhausted"))
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        for name in ["evidence", "stdout", "stderr"] {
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
