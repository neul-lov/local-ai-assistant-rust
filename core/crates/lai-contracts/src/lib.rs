//! Contracts layer: typed interfaces and schemas shared by every other layer.
//!
//! Depends on nothing else in the workspace (port of the Python package `lai_core.contracts`).

pub mod audit;
pub mod base;
pub mod browser_policy;
pub mod chat;
pub mod components;
pub mod config;
pub mod correlation;
pub mod dispatch;
pub mod errors;
pub mod ipc;
pub mod ipc_payloads;
pub mod lifecycle;
pub mod security;
pub mod settings;
pub mod storage;
pub mod tasks;
pub mod text_search;
pub mod version;

pub use base::{utc_now, JsonMap, JsonValue, Timestamp};
pub use errors::{ErrorCode, ErrorKind, LaiError, LaiResult};
