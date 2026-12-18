//! Small helpers that reproduce Python value handling (`json.dumps`, float `repr`, slicing by
//! characters, exception class names).

use std::time::Instant;

use lai_contracts::errors::{ErrorKind, LaiError};
use lai_contracts::JsonValue;

/// Python `text[:n]` (counts characters, not bytes).
pub(crate) fn truncate_chars(text: &str, n: usize) -> String {
    match text.char_indices().nth(n) {
        Some((idx, _)) => text[..idx].to_string(),
        None => text.to_string(),
    }
}

/// Number of characters (Python `len(text)`).
pub(crate) fn char_len(text: &str) -> usize {
    text.chars().count()
}

/// Python `text[start:end]` by characters.
pub(crate) fn slice_chars(text: &str, start: usize, end: usize) -> String {
    text.chars()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect()
}

/// Python `repr(float)`: the shortest round-trip digits, in exponent form below 1e-4 and from
/// 1e16 on (`1e+16`, `1.5e-05`, `84.0`).
pub(crate) fn py_float_repr(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0"
        } else {
            "0.0"
        }
        .to_string();
    }
    let sci = format!("{value:e}");
    let (mantissa, exp) = sci.split_once('e').unwrap_or((sci.as_str(), "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let (negative, mantissa) = match mantissa.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, mantissa),
    };
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let sign = if negative { "-" } else { "" };
    if (-4..16).contains(&exp) {
        let point = exp + 1; // digits before the decimal point
        let body = if point <= 0 {
            format!("0.{}{}", "0".repeat((-point) as usize), digits)
        } else if point as usize >= digits.len() {
            format!("{}{}.0", digits, "0".repeat(point as usize - digits.len()))
        } else {
            format!(
                "{}.{}",
                &digits[..point as usize],
                &digits[point as usize..]
            )
        };
        format!("{sign}{body}")
    } else {
        let mant = if digits.len() > 1 {
            format!("{}.{}", &digits[..1], &digits[1..])
        } else {
            digits
        };
        let esign = if exp < 0 { "-" } else { "+" };
        format!("{sign}{mant}e{esign}{:02}", exp.abs())
    }
}

fn dump_into(value: &JsonValue, sort_keys: bool, out: &mut String) {
    match value {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JsonValue::Number(n) => {
            if n.is_f64() {
                out.push_str(&py_float_repr(n.as_f64().unwrap_or(0.0)));
            } else {
                out.push_str(&n.to_string());
            }
        }
        JsonValue::String(s) => {
            out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into()))
        }
        JsonValue::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                dump_into(item, sort_keys, out);
            }
            out.push(']');
        }
        JsonValue::Object(map) => {
            out.push('{');
            let mut entries: Vec<(&String, &JsonValue)> = map.iter().collect();
            if sort_keys {
                entries.sort_by(|a, b| a.0.cmp(b.0));
            }
            for (i, (k, v)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".into()));
                out.push_str(": ");
                dump_into(v, sort_keys, out);
            }
            out.push('}');
        }
    }
}

/// Python `json.dumps(value, ensure_ascii=False[, sort_keys=True])`: `", "` and `": "` separators,
/// floats as Python prints them.
pub(crate) fn py_dumps(value: &JsonValue, sort_keys: bool) -> String {
    let mut out = String::new();
    dump_into(value, sort_keys, &mut out);
    out
}

pub(crate) fn to_json<T: serde::Serialize>(value: &T) -> JsonValue {
    serde_json::to_value(value).unwrap_or(JsonValue::Null)
}

/// Python `round(value, 3)` of the milliseconds since `started`.
pub(crate) fn elapsed_ms(started: Instant) -> f64 {
    (started.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0
}

/// The Python exception class name of an error (`type(exc).__name__`).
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

/// `f"{type(exc).__name__}: {exc}"`.
pub(crate) fn describe_error(err: &LaiError) -> String {
    format!("{}: {}", python_error_type(err), err.message)
}

/// The text of a caught panic (a tool bug), for `TOOL_FAILED` / `AGENT_ERROR` messages.
pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        format!("panic: {s}")
    } else if let Some(s) = payload.downcast_ref::<String>() {
        format!("panic: {s}")
    } else {
        "panic".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn float_repr_matches_python() {
        assert_eq!(py_float_repr(84.0), "84.0");
        assert_eq!(py_float_repr(0.5), "0.5");
        assert_eq!(py_float_repr(1e16), "1e+16");
        assert_eq!(py_float_repr(1.5e-5), "1.5e-05");
        assert_eq!(py_float_repr(0.0001), "0.0001");
        assert_eq!(py_float_repr(123456789.125), "123456789.125");
        assert_eq!(py_float_repr(-2.5e300), "-2.5e+300");
        assert_eq!(py_float_repr(1e15), "1000000000000000.0");
        assert_eq!(py_float_repr(0.1 + 0.2), "0.30000000000000004");
    }

    #[test]
    fn dumps_like_python() {
        let v = json!({"b": [1, 2.0, "é\n"], "a": null, "c": {"x": true}});
        assert_eq!(
            py_dumps(&v, false),
            r#"{"b": [1, 2.0, "é\n"], "a": null, "c": {"x": true}}"#
        );
        assert_eq!(
            py_dumps(&v, true),
            r#"{"a": null, "b": [1, 2.0, "é\n"], "c": {"x": true}}"#
        );
        assert_eq!(truncate_chars("가나다", 2), "가나");
        assert_eq!(slice_chars("가나다라", 1, 3), "나다");
    }
}
