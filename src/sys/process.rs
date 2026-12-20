//! Unix process signalling wrappers (T00 Q7).
//!
//! This is the only module besides `std` FFI call sites in
//! `CommandExt::pre_exec` (here) that contains `unsafe`. Every
//! block carries a `// SAFETY:` note stating the invariant, and
//! each public function is exercised by a test below that would
//! fail if the invariant broke (e.g. signalling the wrong group).

use std::io;
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus};

/// Signal sent to a process group by [`kill_group`].
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupSignal {
    Term,
    Kill,
}

/// Whether `pid` names a live process (`kill(pid, 0)`; EPERM
/// counts as alive — the process exists but is not ours).
/// Non-positive pids are never probed.
#[cfg(unix)]
pub fn probe_pid(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: `kill` with signal 0 only checks existence/permission;
    // it dereferences no pointers and `pid` is a plain integer the
    // caller obtained from a spawned `Child::id` (or a persisted
    // worker pid validated `> 0` by the caller).
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Whether any process remains in the group led by `pgid`
/// (`kill(-pgid, 0)`; EPERM counts as alive, ESRCH as gone).
#[cfg(unix)]
pub fn process_group_alive(pgid: i32) -> bool {
    if pgid <= 1 {
        return false;
    }
    // SAFETY: as `probe_pid`, plus the negative pid is formed only
    // after the `pgid <= 1` guard above, so `-pgid` cannot be 0
    // (which would mean "caller's own group") or overflow.
    let rc = unsafe { libc::kill(-pgid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Signal the whole process group whose leader is `pgid`
/// (`kill(-pgid, sig)`). Returns true iff the signal was sent.
/// `pgid <= 1` is refused, so this can never signal init or hang
/// on a bogus/overflowed negative pid.
#[cfg(unix)]
pub fn kill_group(pgid: i32, signal: GroupSignal) -> bool {
    if pgid <= 1 {
        return false;
    }
    let sig = match signal {
        GroupSignal::Term => libc::SIGTERM,
        GroupSignal::Kill => libc::SIGKILL,
    };
    // SAFETY: same invariant as `process_group_alive`; `sig` is one
    // of the two libc constants above, never caller-supplied bits.
    let rc = unsafe { libc::kill(-pgid, sig) };
    rc == 0
}

/// Put the child in its own session (`setsid` in `pre_exec`) so
/// its pid is also its process-group id and [`kill_group`] on it
/// reaches grandchildren, not the caller's group.
#[cfg(unix)]
pub fn detach(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: `CommandExt::pre_exec` requires the closure to be
    // async-signal-safe between fork and exec. `libc::setsid` is
    // on the POSIX async-signal-safe list, touches no memory, and
    // takes no arguments; the error branch only reads errno via
    // `last_os_error`, matching the pre-T00 inline code exactly.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Like [`detach`], plus `fchdir` to `cwd` in the same
/// `pre_exec` (single callback): the child starts inside the
/// already-open directory `cwd` refers to, so no path-based
/// `current_dir` can be raced by a symlink swap in between
/// (T00b follow-up: shell-tool cwd confinement via a `cap-std`
/// handle opened by the caller).
///
/// Ownership invariant (D2): this function takes a private
/// duplicate of `cwd` (`try_clone`, which dups with
/// `O_CLOEXEC`) and moves the owned fd into the `pre_exec`
/// closure. The `Command` therefore owns the fd for exactly
/// its own lifetime: the caller may drop `cwd` (or any other
/// handle) before `spawn()` without the fd number being
/// reused under the child. The duplicate is CLOEXEC, so it
/// is closed in the child at `exec` and is never inherited
/// by the shell's own children; in the parent it is closed
/// when the `Command` is dropped.
#[cfg(unix)]
pub fn detach_at_dir(cmd: &mut Command, cwd: &cap_std::fs::Dir) -> std::io::Result<()> {
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    let fd: OwnedFd = cwd.try_clone()?.into_std_file().into();
    // SAFETY: same `pre_exec` contract as `detach`. `setsid` and
    // `fchdir` are async-signal-safe. `fd` is an `OwnedFd` moved
    // into the closure and owned by `cmd`, so the raw fd number
    // read inside the closure is valid for the Command's whole
    // lifetime regardless of what the caller does with `cwd`;
    // it cannot be closed/reused under the child between here
    // and `spawn()`. CLOEXEC (from the dup in `try_clone`)
    // closes it in the child at `exec`, after `fchdir`.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fchdir(fd.as_raw_fd()) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn detach_at_dir(_cmd: &mut Command, _cwd: &cap_std::fs::Dir) -> std::io::Result<()> {
    Ok(())
}

#[cfg(not(unix))]
pub fn probe_pid(_pid: i32) -> bool {
    // No portable probe without the platform crate; stay
    // conservative (assume alive), matching the pre-T00 stub.
    true
}

#[cfg(not(unix))]
pub fn process_group_alive(_pgid: i32) -> bool {
    false
}

#[cfg(not(unix))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupSignal {
    Term,
    Kill,
}

#[cfg(not(unix))]
pub fn kill_group(_pgid: i32, _signal: GroupSignal) -> bool {
    false
}

#[cfg(not(unix))]
pub fn detach(_cmd: &mut Command) {}

/// Terminate the whole process group whose leader pid is published in
/// `pid_shared`: SIGTERM, poll ~2s for the group to disappear, then
/// SIGKILL if anything remains. The pid may not have been published yet
/// (spawn race) — poll briefly for it; a poisoned lock is recovered
/// rather than panicking. Moved verbatim from `tools/local.rs` (T00b A4)
/// so the shell tool and workflow test runner share one implementation.
#[cfg(unix)]
pub fn terminate_process_group(pid_shared: &std::sync::Arc<std::sync::Mutex<Option<i32>>>) {
    let read_pid = |pid_shared: &std::sync::Arc<std::sync::Mutex<Option<i32>>>| -> Option<i32> {
        match pid_shared.lock() {
            Ok(slot) => *slot,
            Err(poisoned) => *poisoned.into_inner(),
        }
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
    let mut pid = read_pid(pid_shared);
    while pid.is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
        pid = read_pid(pid_shared);
    }
    let Some(pid) = pid else {
        return;
    };
    if pid <= 1 {
        return;
    }
    if !process_group_alive(pid) {
        // Already exited (e.g. it finished just as the timeout fired).
        return;
    }
    let _ = kill_group(pid, GroupSignal::Term);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        if !process_group_alive(pid) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if process_group_alive(pid) {
        let _ = kill_group(pid, GroupSignal::Kill);
    }
}

/// Run an already configured spawn and its capture worker with a wall-clock
/// deadline. The spawn closure must create a process group on Unix.
pub(crate) fn capture_with_timeout<T: Send + 'static>(
    spawn: impl FnOnce() -> io::Result<Child> + Send + 'static,
    capture: impl FnOnce(Child) -> io::Result<T> + Send + 'static,
    timeout: std::time::Duration,
) -> io::Result<Option<T>> {
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    let (tx, rx) = mpsc::channel();
    let pid_shared = Arc::new(Mutex::new(None::<i32>));
    let pid_for_thread = Arc::clone(&pid_shared);
    let handle = std::thread::spawn(move || {
        let result = spawn().and_then(|child| {
            match pid_for_thread.lock() {
                Ok(mut slot) => *slot = Some(child.id() as i32),
                Err(poisoned) => *poisoned.into_inner() = Some(child.id() as i32),
            }
            capture(child)
        });
        let _ = tx.send(result);
    });
    match rx.recv_timeout(timeout) {
        Ok(result) => {
            let _ = handle.join();
            result.map(Some)
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            #[cfg(unix)]
            terminate_process_group(&pid_shared);
            reap_after_timeout(&rx, handle, std::time::Duration::from_secs(2));
            Ok(None)
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = handle.join();
            Err(io::Error::other(
                "command worker exited without reporting a result",
            ))
        }
    }
}

/// Drain both piped streams concurrently, then always reap the child,
/// even if a sink encountered an error.
pub(crate) fn drain_output<T: Send, U>(
    mut child: Child,
    stdout: impl FnOnce(ChildStdout) -> io::Result<T> + Send,
    stderr: impl FnOnce(ChildStderr) -> io::Result<U>,
) -> io::Result<(ExitStatus, T, U)> {
    let out = child.stdout.take();
    let err = child.stderr.take();
    let (out, err) = std::thread::scope(|scope| {
        let stdout = scope.spawn(move || stdout(out.ok_or_else(missing_pipe)?));
        let stderr = err.ok_or_else(missing_pipe).and_then(stderr);
        let stdout = stdout
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("stdout capture worker exited")));
        (stdout, stderr)
    });
    let status = child.wait()?;
    Ok((status, out?, err?))
}

fn missing_pipe() -> io::Error {
    io::Error::other("command output pipe missing")
}

fn reap_after_timeout<T>(
    rx: &std::sync::mpsc::Receiver<T>,
    handle: std::thread::JoinHandle<()>,
    budget: std::time::Duration,
) {
    // The worker owns the child and both pipes. Dropping its handle lets
    // it finish reaping even when a descendant holds a pipe past cleanup.
    // Late output cannot reach the caller.
    let _ = rx.recv_timeout(budget);
    if handle.is_finished() {
        let _ = handle.join();
    }
}

/// Advisory exclusive lock held on an open file for this guard's
/// lifetime (`flock(2)` with `LOCK_EX | LOCK_NB`, T01 slice 4).
///
/// Flock — not the existence of a lock file — is what decides
/// liveness (T01 D1): the kernel drops the lock when the last
/// descriptor closes, including on `SIGKILL`, so a stale
/// `<data-dir>/ember.lock` file left behind by a crashed daemon never
/// blocks a restart.
#[cfg(unix)]
#[derive(Debug)]
pub struct FileLock {
    /// The locked descriptor; dropping it releases the lock.
    _file: std::fs::File,
}

#[cfg(unix)]
impl FileLock {
    /// Open (create if missing) `path` and try to take the exclusive
    /// lock without blocking. `Ok(None)` means another process holds
    /// it; `Err` means the file could not be opened or a real
    /// `flock` error occurred.
    pub fn try_acquire(path: &std::path::Path) -> std::io::Result<Option<FileLock>> {
        use std::os::fd::AsRawFd;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        // SAFETY: `flock` only acts on the valid fd owned by `file`
        // for this call; it dereferences no pointers and takes no
        // borrowed memory. `file` stays alive (moved into the guard
        // below) so the fd cannot be closed and reused while the
        // lock is held.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(Some(FileLock { _file: file }));
        }
        let err = std::io::Error::last_os_error();
        // EWOULDBLOCK/EAGAIN is the documented "held elsewhere" answer;
        // anything else (EBADF, EINTR, …) is a real error the caller
        // must not mistake for "another instance is running".
        match err.raw_os_error() {
            Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN => Ok(None),
            _ => Err(err),
        }
    }
}

#[cfg(not(unix))]
pub struct FileLock;

#[cfg(not(unix))]
impl FileLock {
    /// No portable equivalent without a platform crate; the daemon
    /// refuses to start rather than pretend it holds a lock.
    pub fn try_acquire(_path: &std::path::Path) -> std::io::Result<Option<FileLock>> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "single-instance flock is only implemented on unix",
        ))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn stalled_capture_cannot_extend_cleanup_budget() {
        use std::sync::mpsc::channel;
        let (release, latch) = channel();
        let (output, rx) = channel();
        let (done, completed) = channel();
        let worker = std::thread::spawn(move || {
            latch.recv().unwrap();
            let _ = output.send(());
            done.send(()).unwrap();
        });
        let (returned, observed) = channel();
        let caller = std::thread::spawn(move || {
            reap_after_timeout(&rx, worker, Duration::from_millis(10));
            returned.send(()).unwrap();
        });
        let result = observed.recv_timeout(Duration::from_secs(1));
        release.send(()).unwrap();
        completed.recv_timeout(Duration::from_secs(1)).unwrap();
        caller.join().unwrap();
        result.expect("cleanup must return while output is held open");
    }

    // On macOS the reaped PID may disappear before its process group.
    // Synchronize on both kernel observations within the original deadline.
    fn wait_dead(pid: i32) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if !probe_pid(pid) && !process_group_alive(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        !probe_pid(pid) && !process_group_alive(pid)
    }

    #[test]
    fn probe_and_kill_group_on_real_child() {
        // Our own pid is alive; bogus pids are not probed / not signalled.
        assert!(probe_pid(std::process::id() as i32));
        assert!(!probe_pid(0));
        assert!(!probe_pid(-3));
        assert!(!kill_group(1, GroupSignal::Kill));
        assert!(!kill_group(0, GroupSignal::Term));

        // Spawn `sleep 30` detached (own session/group), kill its
        // group, and assert it is actually gone — the invariant
        // the shell-timeout path relies on.
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        detach(&mut cmd);
        let mut child = cmd.spawn().expect("spawn sleep");
        let pid = child.id() as i32;
        assert!(probe_pid(pid), "sleep {pid} should be alive");
        assert!(process_group_alive(pid));
        assert!(kill_group(pid, GroupSignal::Kill));
        let _ = child.wait();
        assert!(
            wait_dead(pid),
            "sleep {pid} should be gone after group kill"
        );
        assert!(!process_group_alive(pid));
    }

    #[test]
    fn detach_at_dir_chdirs_into_open_dir() {
        let dir = tempfile::tempdir().expect("td");
        let handle = cap_std::fs::Dir::open_ambient_dir(dir.path(), cap_std::ambient_authority())
            .expect("open dir");
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg("pwd").stdin(std::process::Stdio::null());
        detach_at_dir(&mut cmd, &handle).expect("detach_at_dir");
        let out = cmd.output().expect("spawn sh");
        assert!(out.status.success(), "status: {:?}", out.status);
        let expected = std::fs::canonicalize(dir.path()).expect("canonical td");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            expected.display().to_string()
        );
    }

    /// D2 regression: the Command owns a private duplicate, so
    /// dropping the caller's directory handle (and reusing its
    /// fd number for unrelated files) before spawn cannot make
    /// the child `fchdir` into the wrong directory.
    #[test]
    fn detach_at_dir_survives_handle_drop() {
        let dir = tempfile::tempdir().expect("td");
        let handle = cap_std::fs::Dir::open_ambient_dir(dir.path(), cap_std::ambient_authority())
            .expect("open dir");
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg("pwd").stdin(std::process::Stdio::null());
        detach_at_dir(&mut cmd, &handle).expect("detach_at_dir");
        drop(handle);
        // Occupy low fd numbers (the dropped handle's number
        // first) with unrelated files kept alive across spawn.
        let mut keep_alive = Vec::new();
        for _ in 0..20 {
            keep_alive.push(std::fs::File::open("/dev/null").expect("open /dev/null"));
        }
        assert_eq!(keep_alive.len(), 20);
        let out = cmd.output().expect("spawn sh");
        assert!(out.status.success(), "status: {:?}", out.status);
        let expected = std::fs::canonicalize(dir.path()).expect("canonical td");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            expected.display().to_string(),
            "child must fchdir into the temp dir even after the caller handle was dropped"
        );
        assert_eq!(keep_alive.len(), 20);
    }

    /// D2 (Linux): the duplicated fd is CLOEXEC, so it must not
    /// be inherited by the shell's own children.
    #[cfg(target_os = "linux")]
    #[test]
    fn detach_at_dir_dup_fd_not_inherited_by_child() {
        use std::collections::HashSet;
        // Descriptor numbers are reused while other tests run. Match only
        // handles to our unique directory, excluding the /proc iterator.
        fn parent_fds(target: &std::path::Path) -> HashSet<String> {
            std::fs::read_dir("/proc/self/fd")
                .expect("read /proc/self/fd")
                .flatten()
                .filter(|entry| std::fs::read_link(entry.path()).is_ok_and(|path| path == target))
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        }
        let dir = tempfile::tempdir().expect("td");
        let handle = cap_std::fs::Dir::open_ambient_dir(dir.path(), cap_std::ambient_authority())
            .expect("open dir");
        // Occupy low fd numbers so the duplicate gets a number
        // well above the child's own low fd allocations (0,1,2,…).
        let mut keep_alive = Vec::new();
        for _ in 0..20 {
            keep_alive.push(std::fs::File::open("/dev/null").expect("open /dev/null"));
        }
        let target = dir.path().canonicalize().expect("canonical temp dir");
        let before = parent_fds(&target);
        assert_eq!(before.len(), 1, "expected the original directory handle");
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg("ls /proc/self/fd")
            .stdin(std::process::Stdio::null());
        detach_at_dir(&mut cmd, &handle).expect("detach_at_dir");
        let after = parent_fds(&target);
        let new_fds: Vec<&String> = after.difference(&before).collect();
        assert!(
            !new_fds.is_empty(),
            "the private duplicate fd should appear in the parent after detach_at_dir"
        );
        let out = cmd.output().expect("spawn sh");
        assert!(out.status.success(), "status: {:?}", out.status);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let child_fds: HashSet<&str> = stdout.split_whitespace().collect();
        for fd in &new_fds {
            assert!(
                !child_fds.contains(fd.as_str()),
                "duplicated fd {fd} leaked into the shell's children: {child_fds:?}"
            );
        }
        assert_eq!(keep_alive.len(), 20);
    }
}

#[cfg(all(test, unix))]
mod file_lock_tests {
    use super::FileLock;

    /// A second descriptor is refused while the first guard lives,
    /// and dropping the guard releases the lock even though the
    /// lock *file* still exists (T01 D1: flock, not file presence).
    #[test]
    fn flock_excludes_second_open_and_releases_on_drop() {
        let td = tempfile::tempdir().expect("tempdir");
        let path = td.path().join("ember.lock");
        let first = FileLock::try_acquire(&path)
            .expect("first acquire")
            .expect("first acquire must lock");
        assert!(
            FileLock::try_acquire(&path)
                .expect("second acquire")
                .is_none(),
            "a second open must be refused while the lock is held"
        );
        drop(first);
        assert!(
            FileLock::try_acquire(&path)
                .expect("third acquire")
                .is_some(),
            "a persistent lock file must not block after the guard is dropped"
        );
    }

    #[test]
    fn flock_reports_real_errors_not_contention() {
        let td = tempfile::tempdir().expect("tempdir");
        let missing_parent = td.path().join("no-such-dir").join("ember.lock");
        assert!(
            FileLock::try_acquire(&missing_parent).is_err(),
            "an unopenable path is an error, never 'another instance is running'"
        );
    }
}
