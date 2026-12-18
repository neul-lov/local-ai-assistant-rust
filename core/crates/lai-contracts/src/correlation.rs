//! Identifiers used to correlate log lines with IPC requests.
//!
//! Python keeps them in `ContextVar`s defined here so that every layer can read and set them. In
//! Rust the per-task storage (`tokio::task_local!`) lives in the infrastructure crate, next to the
//! logger and the IPC server, which are its only users; this module holds the pure parts.

/// Log field / context name of the current IPC request id (Python `request_id_var`).
pub const REQUEST_ID_VAR: &str = "lai_request_id";
/// Log field / context name of the current IPC connection id (Python `connection_id_var`).
pub const CONNECTION_ID_VAR: &str = "lai_connection_id";

/// The correlation identifiers of the code currently running (both default to `None`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Correlation {
    pub request_id: Option<String>,
    pub connection_id: Option<String>,
}
