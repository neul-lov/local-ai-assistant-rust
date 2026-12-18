//! Platform layer: OS specific integrations (port of `lai_core.platform`).
//!
//! The production target is macOS (Darwin). Every facility also has a Linux implementation so the
//! server runs and the test suite passes on Linux; the composition root calls
//! [`darwin::require_darwin`] where the Python core refused to start elsewhere.
//!
//! Depends only on `lai-contracts`. This is the only crate (besides narrow fd plumbing elsewhere)
//! that may use `unsafe` (libc calls).

pub mod darwin;
pub mod instance_lock;
pub mod paths;
pub mod peercred;
pub mod process_memory;

pub use darwin::{is_darwin, require_darwin};
pub use instance_lock::InstanceLock;
pub use paths::{
    current_egid, current_euid, default_base_dir, ensure_private_dir, home_dir, with_umask,
    PRIVATE_DIR_MODE,
};
pub use peercred::{DarwinPeerVerifier, KernelPeerVerifier};
pub use process_memory::{
    group_footprint, model_process_bytes, phys_footprint, process_group_members, DarwinMemoryProbe,
    HostMemoryProbe,
};
