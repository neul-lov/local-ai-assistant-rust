//! Infrastructure layer base (port of `lai_core.infrastructure.{config,logging}` and the runtime
//! part of `lai_core.contracts.correlation`).
//!
//! * [`config`]: `AppSettings` loading (defaults < TOML file < `LAI_*` environment < overrides).
//! * [`logging`]: JSON-lines logging with secret redaction; also the `log` facade backend so every
//!   crate's `log::info!(..)` ends up in the same lines.
//! * [`correlation`]: per-task request / connection ids (`tokio::task_local!`).

pub mod config;
pub mod correlation;
pub mod logging;

pub use config::{load_settings, load_settings_with_env, AppSettings};
pub use logging::{configure_logging, log_event, redact};
