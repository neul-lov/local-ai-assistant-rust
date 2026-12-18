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

/// Python `json.dumps(value, ensure_ascii=False)`: default separators `", "` and `": "`, floats in
/// Python `repr` form, non-ASCII characters written as they are.
pub(crate) fn py_json<T: serde::Serialize + ?Sized>(value: &T) -> String {
    let mut out = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut out, PyFormatter);
    // Serializing plain data into a Vec cannot fail.
    value
        .serialize(&mut ser)
        .expect("JSON serialization of plain data");
    String::from_utf8(out).expect("serde_json writes UTF-8")
}

struct PyFormatter;

impl serde_json::ser::Formatter for PyFormatter {
    fn begin_array_value<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> std::io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_key<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> std::io::Result<()> {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_value<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        writer.write_all(b": ")
    }

    fn write_f64<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
        value: f64,
    ) -> std::io::Result<()> {
        writer.write_all(py_float_repr(value).as_bytes())
    }

    fn write_f32<W: ?Sized + std::io::Write>(
        &mut self,
        writer: &mut W,
        value: f32,
    ) -> std::io::Result<()> {
        writer.write_all(py_float_repr(f64::from(value)).as_bytes())
    }
}

/// Python `repr(float)`: the shortest round-tripping digits, positional for exponents in
/// `-4..16`, otherwise scientific with a signed, at least two-digit exponent.
pub(crate) fn py_float_repr(value: f64) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0"
        } else {
            "0.0"
        }
        .into();
    }
    let sci = format!("{:e}", value.abs());
    let (mantissa, exp) = sci.split_once('e').expect("scientific form");
    let exp: i32 = exp.parse().expect("exponent");
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let sign = if value < 0.0 { "-" } else { "" };
    if (-4..16).contains(&exp) {
        let body = if exp < 0 {
            format!("0.{}{}", "0".repeat((-exp - 1) as usize), digits)
        } else {
            let point = exp as usize + 1;
            if digits.len() > point {
                format!("{}.{}", &digits[..point], &digits[point..])
            } else {
                format!("{}{}.0", digits, "0".repeat(point - digits.len()))
            }
        };
        format!("{sign}{body}")
    } else {
        let mant = if digits.len() > 1 {
            format!("{}.{}", &digits[..1], &digits[1..])
        } else {
            digits
        };
        let esign = if exp < 0 { '-' } else { '+' };
        format!("{sign}{mant}e{esign}{:02}", exp.abs())
    }
}

/// Python `json.loads(text, strict=False)`: control characters are allowed inside strings.
pub(crate) fn json_loads_lenient(text: &str) -> Result<JsonValue, serde_json::Error> {
    let mut escaped = String::with_capacity(text.len());
    let mut in_string = false;
    let mut backslash = false;
    for c in text.chars() {
        if in_string {
            if backslash {
                backslash = false;
            } else if c == '\\' {
                backslash = true;
            } else if c == '"' {
                in_string = false;
            } else if (c as u32) < 0x20 {
                escaped.push_str(&format!("\\u{:04x}", c as u32));
                continue;
            }
        } else if c == '"' {
            in_string = true;
        }
        escaped.push(c);
    }
    serde_json::from_str(&escaped)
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

    #[test]
    fn python_json_and_float_repr() {
        assert_eq!(py_float_repr(1.0), "1.0");
        assert_eq!(py_float_repr(0.7), "0.7");
        assert_eq!(py_float_repr(1e-5), "1e-05");
        assert_eq!(py_float_repr(0.0001), "0.0001");
        assert_eq!(py_float_repr(1e16), "1e+16");
        assert_eq!(py_float_repr(123456.5), "123456.5");
        assert_eq!(py_float_repr(-2.5e-7), "-2.5e-07");
        assert_eq!(py_float_repr(1e15), "1000000000000000.0");
        let value = serde_json::json!({"a": [1, 2.0, "가"], "b": {"c": null}});
        assert_eq!(
            py_json(&value),
            r#"{"a": [1, 2.0, "가"], "b": {"c": null}}"#
        );
    }

    #[test]
    fn lenient_json_accepts_raw_control_characters_in_strings() {
        let value = json_loads_lenient("{\"a\": \"x\ny\"}").unwrap();
        assert_eq!(value["a"], "x\ny");
        assert!(serde_json::from_str::<JsonValue>("{\"a\": \"x\ny\"}").is_err());
    }
}
