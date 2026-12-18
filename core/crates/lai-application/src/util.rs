//! Small helpers shared by the application modules.

use lai_contracts::errors::{ErrorKind, LaiError};
use lai_contracts::JsonValue;

/// Python `text[:n]` (counts characters, not bytes).
pub(crate) fn truncate_chars(text: &str, n: usize) -> String {
    match text.char_indices().nth(n) {
        Some((idx, _)) => text[..idx].to_string(),
        None => text.to_string(),
    }
}

/// The Python exception class name of an error (`type(exc).__name__`), used in audit details and
/// lifecycle error reports.
pub(crate) fn python_error_type(err: &LaiError) -> &'static str {
    use ErrorKind as K;
    match err.kind {
        K::Lai => "LAIError",
        K::Protocol => "ProtocolError",
        K::FrameTooLarge => "FrameTooLargeError",
        K::Authentication => "AuthenticationError",
        K::RequestTimeout => "RequestTimeoutError",
        K::RequestCancelled => "RequestCancelledError",
        K::ResourceExhausted => "ResourceExhaustedError",
        K::ShuttingDown => "ShuttingDownError",
        K::NotFound => "NotFoundError",
        K::PermissionDenied => "PermissionDeniedError",
        K::Storage => "StorageError",
        K::DatabaseCorrupt => "DatabaseCorruptError",
        K::Migration => "MigrationError",
        K::Config => "ConfigError",
        K::SecurityPolicy => "SecurityPolicyError",
        K::Lifecycle => "LifecycleError",
        K::Internal => "InternalError",
        K::Conflict => "ConflictError",
        K::Suspended => "SuspendedError",
        K::ModelNotLoaded => "ModelNotLoadedError",
        K::ModelLoad => "ModelLoadError",
        K::ModelCrashed => "ModelCrashedError",
        K::MemoryCapExceeded => "MemoryCapExceededError",
        K::ContextOverflow => "ContextOverflowError",
        K::Model => "ModelError",
        K::BrowserUnavailable => "BrowserUnavailableError",
        K::Browser => "BrowserError",
        K::BrowserOp => "BrowserOpError",
    }
}

/// Python `bool(value)` for a JSON value.
pub(crate) fn truthy(value: &JsonValue) -> bool {
    match value {
        JsonValue::Null => false,
        JsonValue::Bool(b) => *b,
        JsonValue::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        JsonValue::String(s) => !s.is_empty(),
        JsonValue::Array(a) => !a.is_empty(),
        JsonValue::Object(o) => !o.is_empty(),
    }
}

/// Python `round(value, digits)` (half-to-even is not reproduced; the difference is below the
/// printed precision).
pub(crate) fn round_to(value: f64, digits: i32) -> f64 {
    let factor = 10f64.powi(digits);
    (value * factor).round() / factor
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_counts_characters() {
        assert_eq!(truncate_chars("가나다라", 2), "가나");
        assert_eq!(truncate_chars("ab", 5), "ab");
        assert_eq!(truncate_chars("", 0), "");
    }
}
