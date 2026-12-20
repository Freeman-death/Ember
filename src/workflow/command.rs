//! Confined shell execution for an already claimed graph attempt.
use super::{def::CommandConfig, evidence, sha256_hex};
use crate::store::runs::NodeRunRecord;
use crate::sys::{env, process};
use cap_fs_ext::{DirExt, MetadataExt};
use cap_std::fs::{Dir, File, OpenOptions};
use sha2::{Digest, Sha256};
use std::io::{self, Read, Seek, Write};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

pub(crate) struct CommandResult {
    file: File,
    pub exit_code: i64,
    pub log_path: String,
    pub log_hash: String,
    pub tail: String,
}

fn denied() -> io::Error {
    io::ErrorKind::PermissionDenied.into()
}

pub(crate) fn valid_allow(entry: &str) -> bool {
    let name = entry.strip_suffix('*').unwrap_or(entry);
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

// Check each expanded name, including locale variables and operator grants.
fn secret_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    [
        "SECRET",
        "TOKEN",
        "PASSWORD",
        "PASSWD",
        "PASSPHRASE",
        "CREDENTIAL",
        "AUTHORIZATION",
        "OAUTH",
        "COOKIE",
        "BEARER",
        "APIKEY",
        "PRIVATEKEY",
        "ACCESSKEY",
        "SIGNINGKEY",
        "DATABASE_URL",
    ]
    .iter()
    .any(|marker| upper.contains(marker))
        || upper.ends_with("_PWD")
        || upper
            .split('_')
            .any(|word| matches!(word, "KEY" | "PASS" | "PAT" | "JWT" | "AUTH"))
}

pub(super) fn apply_environment(cmd: &mut Command, allow: &[String]) -> io::Result<()> {
    if !allow.iter().all(|e| valid_allow(e)) {
        return Err(denied());
    }
    let mut extra = std::env::var(env::ALLOW_ENV_VAR).unwrap_or_default();
    if extra.split(',').any(|e| e.trim() == "*") {
        return Err(denied());
    }
    for entry in allow {
        extra.push(',');
        extra.push_str(entry);
    }
    cmd.env_clear().envs(
        env::filtered_env(std::env::vars_os(), Some(&extra))
            .into_iter()
            .filter(|(name, _)| name.to_str().is_some_and(|n| !secret_name(n))),
    );
    Ok(())
}

fn shell(workspace: &Dir, command: &str, allow: &[String]) -> io::Result<Command> {
    if !cfg!(unix) {
        return Err(denied());
    }
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(command).stdin(Stdio::null());
    apply_environment(&mut cmd, allow)?;
    process::detach_at_dir(&mut cmd, workspace)?;
    Ok(cmd)
}

fn reserve(data: &Dir, nr: &NodeRunRecord) -> io::Result<(File, String)> {
    let mut dir = data.try_clone()?;
    let mut path = String::new();
    if nr.attempt <= 0 || nr.branch_id.is_empty() {
        return Err(denied());
    }
    for segment in ["runs", &nr.run_id, &nr.node_key] {
        if matches!(segment, "" | "." | "..") || segment.contains(['/', '\\', '\0']) {
            return Err(denied());
        }
        match dir.create_dir(segment) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            other => other?,
        }
        dir.open(".")?.sync_all()?;
        dir = dir.open_dir_nofollow(segment)?;
        path.push_str(segment);
        path.push('/');
    }
    let suffix = if nr.branch_id == "main" {
        String::new()
    } else {
        format!("-{}", sha256_hex(nr.branch_id.as_bytes()))
    };
    let name = format!("{}{suffix}.log", nr.attempt);
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = dir.open_with(&name, &options)?;
    dir.open(".")?.sync_all()?;
    Ok((file, path + name.as_str()))
}

// Resolve the published name again from the pinned data root. The shell
// must not be able to replace a parent or the log with a symlink and
// leave evidence pointing at a different file than the one we hashed.
fn verify_path(data: &Dir, path: &str, file: &File) -> io::Result<()> {
    verified_parent(data, path, file).map(|_| ())
}

fn verified_parent(data: &Dir, path: &str, file: &File) -> io::Result<Dir> {
    let (parent, name) = path.rsplit_once('/').ok_or_else(denied)?;
    let mut dir = data.try_clone()?;
    for component in parent.split('/') {
        dir = dir.open_dir_nofollow(component)?;
    }
    let named = dir.symlink_metadata(name)?;
    let actual = file.metadata()?;
    if !named.is_file()
        || named.nlink() != 1
        || named.dev() != actual.dev()
        || named.ino() != actual.ino()
    {
        return Err(denied());
    }
    Ok(dir)
}

impl CommandResult {
    // Only unlink a rejected attempt's own file through its verified parent.
    pub(crate) fn discard(&self, data: &Dir) -> io::Result<()> {
        discard(data, &self.log_path, &self.file)
    }
}

fn wait(mut child: Child, cancelled: impl Fn() -> bool) -> io::Result<i64> {
    let pid = child.id() as i32;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // A successful shell can still leave background jobs.
                process::kill_group(pid, process::GroupSignal::Kill);
                return Ok(i64::from(status.code().unwrap_or(-1)));
            }
            Ok(None) if !cancelled() => std::thread::sleep(Duration::from_millis(50)),
            other => {
                process::kill_group(pid, process::GroupSignal::Kill);
                let _ = child.wait();
                other?;
                return Err(io::ErrorKind::Interrupted.into());
            }
        }
    }
}

// Keep an independent digest of the bytes observed on the pipe. A command
// may be able to overwrite its own log without changing the inode or size.
fn drain(mut reader: impl Read, log: &mut File) -> io::Result<Sha256> {
    let mut hash = Sha256::new();
    let mut buffer = [0; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(hash),
            Ok(n) => {
                hash.update(&buffer[..n]);
                log.write_all(&buffer[..n])?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

fn verified_tail(file: &mut File, expected: &[u8]) -> io::Result<String> {
    file.sync_all()?;
    let mut hash = Sha256::new();
    let length = file.stream_position()?;
    file.rewind()?;
    let prefix = length.saturating_sub(8192);
    if io::copy(&mut file.take(prefix), &mut hash)? != prefix {
        return Err(denied());
    }
    let mut bytes = Vec::new();
    file.take(8192).read_to_end(&mut bytes)?;
    hash.update(&bytes);
    if file.metadata()?.len() != length || &hash.finalize()[..] != expected {
        return Err(denied());
    }
    let lines = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    let start = lines
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, b)| **b == b'\n')
        .nth(49)
        .map_or(0, |(index, _)| index + 1);
    Ok(String::from_utf8_lossy(&bytes[start..]).into_owned())
}

pub(crate) fn execute(
    workspace: &Dir,
    data_dir: &Dir,
    attempt: &NodeRunRecord,
    config: &CommandConfig,
    env_allow: &[String],
    cancelled: impl Fn() -> bool + Send + 'static,
) -> io::Result<CommandResult> {
    let limit = evidence::test_command_timeout();
    let timeout = config
        .timeout_secs
        .map_or(limit, |v| limit.min(Duration::from_secs(v.get())));
    let mut cmd = shell(workspace, &config.command, env_allow)?;
    let (reader, writer) = io::pipe()?;
    cmd.stdout(writer.try_clone()?).stderr(writer);
    let (mut file, log_path) = reserve(data_dir, attempt)?;
    let (status, hash) = match capture(&file, reader, cmd, cancelled, timeout) {
        Ok(result) => result,
        Err(error) => {
            discard(data_dir, &log_path, &file)?;
            return Err(error);
        }
    };
    // Keep suspect content for diagnosis if verification detects tampering.
    let digest = hash.finalize();
    let tail = verified_tail(&mut file, &digest)?;
    verify_path(data_dir, &log_path, &file)?;
    Ok(CommandResult {
        file,
        exit_code: status.unwrap_or(-1),
        log_path,
        log_hash: format!("{digest:x}"),
        tail,
    })
}

fn capture(
    file: &File,
    reader: io::PipeReader,
    mut cmd: Command,
    cancelled: impl Fn() -> bool + Send + 'static,
    timeout: Duration,
) -> io::Result<(Option<i64>, Sha256)> {
    let mut log = file.try_clone()?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    // Child gets only pipe writers. A late writer cannot mutate a published log.
    std::thread::Builder::new().spawn(move || {
        let result = drain(reader, &mut log);
        let _ = tx.send((result, log));
    })?;
    if cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let status = process::capture_with_timeout(
        move || cmd.spawn(),
        move |child| wait(child, cancelled),
        timeout,
    )?;
    let (result, mut file) = rx
        .recv_timeout(Duration::from_secs(2))
        .map_err(|_| io::ErrorKind::TimedOut)?;
    let mut hash = result?;
    if status.is_none() {
        let footer = format!(
            "\ntimed out after {}s (process group was terminated)\n",
            timeout.as_secs()
        );
        hash.update(footer.as_bytes());
        file.write_all(footer.as_bytes())?;
    }
    Ok((status, hash))
}

fn discard(data: &Dir, path: &str, file: &File) -> io::Result<()> {
    let parent = verified_parent(data, path, file)?;
    let (_, name) = path.rsplit_once('/').ok_or_else(denied)?;
    parent.remove_file(name)?;
    parent.open(".")?.sync_all()
}
