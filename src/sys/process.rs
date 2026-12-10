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
}
