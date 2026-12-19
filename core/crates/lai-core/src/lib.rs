//! Agent Core composition root (port of `lai_core.bootstrap`): the application graph
//! ([`app::CoreApplication`]), the command line ([`cli`]), the IPC schema export ([`schemas`]) and
//! the adapters between crates ([`adapters`]). The `lai-core` binary is a thin wrapper.

pub mod adapters;
pub mod app;
pub mod cli;
pub mod schemas;
