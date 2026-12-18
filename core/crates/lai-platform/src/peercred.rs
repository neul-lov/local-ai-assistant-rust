//! Kernel-attested peer credentials for Unix domain sockets.
//!
//! macOS: `getpeereid(2)` for the effective uid/gid and `LOCAL_PEERPID` for the pid (as the Python
//! core). Linux: `SO_PEERCRED`, which yields uid, gid and pid in one call. Nothing here trusts data
//! sent by the peer.
//!
//! Unlike the Python `DarwinPeerVerifier`, construction does not call `require_darwin()`: the
//! verifier works on both kernels so the IPC server and its tests run on Linux. The production
//! "macOS only" guard stays in the composition root (`require_darwin()` at application start).

use std::os::fd::RawFd;

use lai_contracts::errors::{ErrorCode, LaiError, LaiResult};
use lai_contracts::security::{PeerIdentity, PeerVerifier};

use crate::paths::current_euid;

/// `PeerVerifier` implementation: only peers with `allowed_uid` are accepted.
#[derive(Clone, Debug)]
pub struct KernelPeerVerifier {
    allowed_uid: u32,
}

/// The name used by the Python core and the rest of the port.
pub type DarwinPeerVerifier = KernelPeerVerifier;

impl Default for KernelPeerVerifier {
    fn default() -> Self {
        Self::new(None)
    }
}

impl KernelPeerVerifier {
    /// `allowed_uid` defaults to this process's effective uid.
    pub fn new(allowed_uid: Option<u32>) -> Self {
        Self {
            allowed_uid: allowed_uid.unwrap_or_else(current_euid),
        }
    }

    pub fn allowed_uid(&self) -> u32 {
        self.allowed_uid
    }
}

fn last_errno_error() -> LaiError {
    let err = std::io::Error::last_os_error();
    let errno = err.raw_os_error().unwrap_or(0);
    // `os.strerror` text, without Rust's " (os error N)" suffix.
    let text = err.to_string();
    let text = match text.rfind(" (os error") {
        Some(idx) => text[..idx].to_string(),
        None => text,
    };
    LaiError::auth("getpeereid failed")
        .code(ErrorCode::PeerRejected)
        .detail("errno", errno)
        .detail("error", text)
}

#[cfg(target_os = "macos")]
fn identify_fd(fd: RawFd) -> LaiResult<PeerIdentity> {
    const SOL_LOCAL: libc::c_int = 0;
    const LOCAL_PEERPID: libc::c_int = 0x002;

    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: valid out-pointers to locals; an invalid fd only makes the call fail.
    if unsafe { libc::getpeereid(fd, &mut uid, &mut gid) } != 0 {
        return Err(last_errno_error());
    }
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: `pid`/`len` are valid for writes of the sizes given.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            SOL_LOCAL,
            LOCAL_PEERPID,
            (&mut pid as *mut libc::pid_t).cast(),
            &mut len,
        )
    };
    let pid = (rc == 0).then_some(pid as u32);
    Ok(PeerIdentity { uid, gid, pid })
}

#[cfg(target_os = "linux")]
fn identify_fd(fd: RawFd) -> LaiResult<PeerIdentity> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred`/`len` are valid for writes of the sizes given.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(last_errno_error());
    }
    // An unconnected socket reports pid 0 / uid -1; treat that like getpeereid's ENOTCONN.
    if cred.pid <= 0 && cred.uid == u32::MAX {
        return Err(LaiError::auth("getpeereid failed")
            .code(ErrorCode::PeerRejected)
            .detail("errno", libc::ENOTCONN)
            .detail("error", "Socket is not connected"));
    }
    let pid = (cred.pid > 0).then_some(cred.pid as u32);
    Ok(PeerIdentity {
        uid: cred.uid,
        gid: cred.gid,
        pid,
    })
}

impl PeerVerifier for KernelPeerVerifier {
    fn identify(&self, fd: i32) -> LaiResult<PeerIdentity> {
        identify_fd(fd)
    }

    fn verify(&self, fd: i32) -> LaiResult<PeerIdentity> {
        let identity = identify_fd(fd)?;
        if identity.uid != self.allowed_uid {
            return Err(LaiError::auth("peer uid is not allowed")
                .code(ErrorCode::PeerRejected)
                .detail("peer_uid", identity.uid)
                .detail("allowed_uid", self.allowed_uid));
        }
        Ok(identity)
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    use lai_contracts::errors::ErrorKind;

    use super::*;
    use crate::paths::current_egid;

    #[test]
    fn identify_reports_our_uid_and_pid() {
        let (a, _b) = UnixStream::pair().unwrap();
        let identity = KernelPeerVerifier::default()
            .identify(a.as_raw_fd())
            .unwrap();
        assert_eq!(identity.uid, current_euid());
        assert_eq!(identity.gid, current_egid());
        assert_eq!(identity.pid, Some(std::process::id()));
    }

    #[test]
    fn verify_rejects_other_uid() {
        let (a, _b) = UnixStream::pair().unwrap();
        let verifier = KernelPeerVerifier::new(Some(current_euid() + 1));
        let err = verifier.verify(a.as_raw_fd()).unwrap_err();
        assert!(err.is(ErrorKind::Authentication));
        assert_eq!(err.code, ErrorCode::PeerRejected);
        assert_eq!(err.details["peer_uid"], current_euid());
        assert_eq!(
            KernelPeerVerifier::default()
                .verify(a.as_raw_fd())
                .unwrap()
                .uid,
            current_euid()
        );
    }

    #[test]
    fn non_socket_fd_fails() {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` has room for the two descriptors pipe() writes.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let err = KernelPeerVerifier::default().identify(fds[0]).unwrap_err();
        assert!(err.is(ErrorKind::Authentication));
        // SAFETY: closing the descriptors created above.
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }
}
