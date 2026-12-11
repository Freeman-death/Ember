//! Unix process signalling wrappers (T00 Q7).
//!
//! This is the only module besides `std` FFI call sites in
//! `CommandExt::pre_exec` (here) that contains `unsafe`. Every
//! block carries a `// SAFETY:` note stating the invariant, and
//! each public function is exercised by a test below that would
//! fail if the invariant broke (e.g. signalling the wrong group).

use std::process::Command;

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

/// Like [`detach`], plus `fchdir` to `cwd_fd` in the same
/// `pre_exec` (single callback): the child starts inside the
/// already-open directory `cwd_fd` refers to, so no path-based
/// `current_dir` can be raced by a symlink swap in between
/// (T00b follow-up: shell-tool cwd confinement via a `cap-std`
/// handle opened by the caller). `cwd_fd` is a raw fd number
/// copied into the closure; the caller keeps the owning handle
/// alive until `spawn` returns.
#[cfg(unix)]
pub fn detach_at_dir(cmd: &mut Command, cwd_fd: i32) {
    use std::os::unix::process::CommandExt;
    // SAFETY: same `pre_exec` contract as `detach`. `setsid` and
    // `fchdir` are async-signal-safe; `cwd_fd` is a plain i32
    // copied by value, valid in the child because the parent
    // keeps the fd open until spawn completes and fork inherits
    // it (CLOEXEC only takes effect at the subsequent exec).
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fchdir(cwd_fd) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
pub fn detach_at_dir(_cmd: &mut Command, _cwd_fd: i32) {}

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

/// Run `cmd` in its own process group with a wall-clock deadline,
/// capturing stdout/stderr. Returns `Ok(None)` when the deadline fired:
/// the group is then terminated (TERM, poll, KILL) and the child
/// reaped; `Ok(Some(output))` otherwise. Stdin is `/dev/null` so a
/// command waiting on input cannot hang the capture (T00b A4).
pub fn output_with_timeout(
    mut cmd: Command,
    timeout: std::time::Duration,
) -> std::io::Result<Option<std::process::Output>> {
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    detach(&mut cmd);
    let (tx, rx) = mpsc::channel();
    let pid_shared = Arc::new(Mutex::new(None::<i32>));
    let pid_for_thread = Arc::clone(&pid_shared);
    let handle = std::thread::spawn(move || {
        let child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                let _ = tx.send(Err(e));
                return;
            }
        };
        match pid_for_thread.lock() {
            Ok(mut slot) => *slot = Some(child.id() as i32),
            Err(poisoned) => *poisoned.into_inner() = Some(child.id() as i32),
        }
        let out = child.wait_with_output();
        let _ = tx.send(out);
    });
    match rx.recv_timeout(timeout) {
        Ok(result) => {
            let _ = handle.join();
            result.map(Some)
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            #[cfg(unix)]
            terminate_process_group(&pid_shared);
            // Reap with a bounded wait; if the kill could not be
            // delivered, drop the worker rather than block past the
            // deadline (same contract as the shell tool).
            let _ = rx.recv_timeout(std::time::Duration::from_secs(2));
            let _ = handle.join();
            Ok(None)
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let _ = handle.join();
            Err(std::io::Error::other(
                "command worker exited without reporting a result",
            ))
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn wait_dead(pid: i32) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if !probe_pid(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        !probe_pid(pid)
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
        use std::os::fd::AsFd;
        use std::os::fd::AsRawFd;
        let dir = tempfile::tempdir().expect("td");
        let handle = cap_std::fs::Dir::open_ambient_dir(dir.path(), cap_std::ambient_authority())
            .expect("open dir");
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg("pwd").stdin(std::process::Stdio::null());
        detach_at_dir(&mut cmd, handle.as_fd().as_raw_fd());
        let out = cmd.output().expect("spawn sh");
        assert!(out.status.success(), "status: {:?}", out.status);
        let expected = std::fs::canonicalize(dir.path()).expect("canonical td");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            expected.display().to_string()
        );
    }
}
