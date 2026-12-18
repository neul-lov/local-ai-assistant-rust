//! Peer authentication contracts for the local IPC channel.

use serde::{Deserialize, Serialize};

use crate::errors::LaiResult;

/// Kernel-attested identity of the process on the other end of a socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerIdentity {
    pub uid: u32,
    pub gid: u32,
    pub pid: Option<u32>,
}

/// Obtains and validates the peer identity of a connected Unix socket.
///
/// Implementations must use kernel facilities (`getpeereid` / `SO_PEERCRED`), never data supplied
/// by the peer itself.
pub trait PeerVerifier: Send + Sync {
    /// The peer identity; an authentication error if unavailable.
    fn identify(&self, fd: i32) -> LaiResult<PeerIdentity>;
    /// The identity if allowed, else an authentication error with `PEER_REJECTED`.
    fn verify(&self, fd: i32) -> LaiResult<PeerIdentity>;
}
