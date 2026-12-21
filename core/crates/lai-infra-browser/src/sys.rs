//! The few raw descriptor and process-group calls the worker plumbing needs.
//!
//! This is the only module with `unsafe`: every block is a plain libc call on descriptors or
//! process groups we own, needed to hand pipe ends to child processes on fixed numbers and to
//! stop a whole process group. Pipes themselves are made with tokio's safe `pipe()`.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

fn check(rc: libc::c_int) -> io::Result<libc::c_int> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

/// A close-on-exec duplicate of `fd` numbered `min` or above (`fcntl(F_DUPFD_CLOEXEC)`).
pub(crate) fn dup_cloexec_above(fd: &OwnedFd, min: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: fcntl on a descriptor we own; the result is a new descriptor that we then own.
    let new = check(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, min) })?;
    // SAFETY: `new` was just returned by fcntl and is owned by nobody else.
    Ok(unsafe { OwnedFd::from_raw_fd(new) })
}

/// Marks `fd` close-on-exec (it must not leak into Chromium).
pub(crate) fn set_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: F_GETFD/F_SETFD only read and change the descriptor flags.
    unsafe {
        let flags = check(libc::fcntl(fd, libc::F_GETFD))?;
        check(libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC))?;
    }
    Ok(())
}

/// Takes ownership of an inherited descriptor number (the worker's `--event-fd`).
pub(crate) fn file_from_inherited_fd(fd: RawFd) -> io::Result<File> {
    // SAFETY: F_GETFD only checks that the descriptor is open.
    check(unsafe { libc::fcntl(fd, libc::F_GETFD) })?;
    // SAFETY: the descriptor is open and was handed to this process for its exclusive use.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Worker start-up: stdout goes to stderr (stdout is never used for protocol data), and SIGINT
/// is ignored (the core decides when the worker stops; Chromium inherits the ignore).
pub(crate) fn worker_process_setup() {
    // SAFETY: dup2 of the standard descriptors and setting a signal disposition to SIG_IGN.
    unsafe {
        libc::dup2(2, 1);
        libc::signal(libc::SIGINT, libc::SIG_IGN);
    }
}

/// Highest descriptor number (exclusive) a child may have inherited: the soft `RLIMIT_NOFILE`,
/// capped so the scan in the child stays short. Read in the parent (before fork).
pub(crate) fn inherited_fd_limit() -> RawFd {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit only writes the struct we pass.
    let ok = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } == 0;
    if !ok || limit.rlim_cur == libc::RLIM_INFINITY {
        return 65_536;
    }
    limit.rlim_cur.clamp(256, 65_536) as RawFd
}

/// Child side: mark every descriptor from `first` up to `limit` close-on-exec, except `keep`.
/// Python's `subprocess` closes inherited descriptors by default (`close_fds=True`); Rust's
/// `Command` does not, so a descriptor an ancestor left open without close-on-exec (a terminal,
/// a CI runner, launchd) would otherwise reach the worker and Chromium. Async-signal-safe
/// (`fcntl` only; closed numbers just fail with EBADF).
fn child_cloexec_from(first: RawFd, limit: RawFd, keep: &[RawFd]) {
    for fd in first..limit {
        if keep.contains(&fd) {
            continue;
        }
        // SAFETY: fcntl on a descriptor number of the child; errors (not open) are ignored.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }
}

/// The worker process: start it in a new session (its own process group, like Python's
/// `start_new_session=True`) and let it inherit `keep` (like `pass_fds=(keep,)`) and nothing else
/// beyond stdio.
pub(crate) fn spawn_in_new_session_with_fd(cmd: &mut tokio::process::Command, keep: RawFd) {
    let limit = inherited_fd_limit();
    // SAFETY: the closure only makes async-signal-safe calls (setsid, fcntl).
    unsafe {
        cmd.pre_exec(move || child_new_session_keep_fd(keep, limit));
    }
}

/// Chromium: its CDP pipe ends become descriptors 3 (commands in) and 4 (answers out), as
/// `--remote-debugging-pipe` expects; nothing else beyond stdio is inherited.
pub(crate) fn spawn_with_cdp_fds(cmd: &mut tokio::process::Command, read: RawFd, write: RawFd) {
    let limit = inherited_fd_limit();
    // SAFETY: the closure only calls dup2 and fcntl, which are async-signal-safe.
    unsafe {
        cmd.pre_exec(move || child_cdp_fds(read, write, limit));
    }
}

/// Child side, between fork and exec: start a new session (own process group) and let `keep`
/// survive exec. Async-signal-safe.
fn child_new_session_keep_fd(keep: RawFd, limit: RawFd) -> io::Result<()> {
    child_cloexec_from(3, limit, &[keep]);
    // SAFETY: setsid and fcntl are async-signal-safe and only touch the child.
    unsafe {
        check(libc::setsid())?;
        let flags = check(libc::fcntl(keep, libc::F_GETFD))?;
        check(libc::fcntl(keep, libc::F_SETFD, flags & !libc::FD_CLOEXEC))?;
    }
    Ok(())
}

/// Child side, between fork and exec: put the CDP pipe ends on descriptors 3 and 4.
/// `dup2` clears close-on-exec on the new numbers. Async-signal-safe.
fn child_cdp_fds(read: RawFd, write: RawFd, limit: RawFd) -> io::Result<()> {
    // SAFETY: dup2 is async-signal-safe; both sources are open (numbered 64 or above).
    unsafe {
        check(libc::dup2(read, 3))?;
        check(libc::dup2(write, 4))?;
    }
    child_cloexec_from(5, limit, &[]);
    Ok(())
}

/// `killpg(pgid, SIGKILL)`; `false` when it failed (no such group, not permitted).
pub(crate) fn kill_group(pgid: i64) -> bool {
    if pgid <= 1 || pgid > i64::from(libc::pid_t::MAX) {
        return false;
    }
    // SAFETY: sending a signal to a process group has no memory-safety implications.
    unsafe { libc::killpg(pgid as libc::pid_t, libc::SIGKILL) == 0 }
}

/// This process's own process group.
pub(crate) fn own_process_group() -> i64 {
    // SAFETY: getpgid(0) only reads the caller's process group.
    i64::from(unsafe { libc::getpgid(0) })
}
