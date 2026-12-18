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

/// The worker process: start it in a new session (its own process group, like Python's
/// `start_new_session=True`) and let it inherit `keep` (like `pass_fds=(keep,)`).
pub(crate) fn spawn_in_new_session_with_fd(cmd: &mut tokio::process::Command, keep: RawFd) {
    // SAFETY: the closure only makes async-signal-safe calls (setsid, fcntl).
    unsafe {
        cmd.pre_exec(move || child_new_session_keep_fd(keep));
    }
}

/// Chromium: its CDP pipe ends become descriptors 3 (commands in) and 4 (answers out), as
/// `--remote-debugging-pipe` expects.
pub(crate) fn spawn_with_cdp_fds(cmd: &mut tokio::process::Command, read: RawFd, write: RawFd) {
    // SAFETY: the closure only calls dup2, which is async-signal-safe.
    unsafe {
        cmd.pre_exec(move || child_cdp_fds(read, write));
    }
}

/// Child side, between fork and exec: start a new session (own process group) and let `keep`
/// survive exec. Async-signal-safe.
fn child_new_session_keep_fd(keep: RawFd) -> io::Result<()> {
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
fn child_cdp_fds(read: RawFd, write: RawFd) -> io::Result<()> {
    // SAFETY: dup2 is async-signal-safe; both sources are open (numbered 64 or above).
    unsafe {
        check(libc::dup2(read, 3))?;
        check(libc::dup2(write, 4))?;
    }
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
