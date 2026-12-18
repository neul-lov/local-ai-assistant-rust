//! Secret redaction of structured details.
//!
//! This mirrors `redact` in the Python core's `lai_core/infrastructure/logging.py` (the logging
//! crate has its own copy); keep the two in sync.

use lai_contracts::settings::looks_like_secret_key;
use lai_contracts::{JsonMap, JsonValue};

/// Replacement for values whose key looks like a secret.
pub const REDACTED: &str = "[REDACTED]";

/// Recursively replace values whose key looks like a secret.
pub fn redact(value: &JsonValue) -> JsonValue {
    match value {
        JsonValue::Object(map) => JsonValue::Object(redact_map(map)),
        JsonValue::Array(items) => JsonValue::Array(items.iter().map(redact).collect()),
        other => other.clone(),
    }
}

/// [`redact`] for a JSON object.
pub fn redact_map(map: &JsonMap) -> JsonMap {
    map.iter()
        .map(|(k, v)| {
            let value = if looks_like_secret_key(k) {
                JsonValue::String(REDACTED.to_string())
            } else {
                redact(v)
            };
            (k.clone(), value)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redacts_nested_secret_keys() {
        let value =
            json!({"token": "x", "nested": {"password": "pw", "ok": [{"api_key": 1}]}, "n": 1});
        assert_eq!(
            redact(&value),
            json!({"token": "[REDACTED]", "nested": {"password": "[REDACTED]", "ok": [{"api_key": "[REDACTED]"}]}, "n": 1})
        );
    }
}
