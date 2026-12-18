//! Small helpers that reproduce the Python worker's value handling (`str()`, truthiness,
//! `repr()`, slicing by characters) and its bounded line reading.

use std::io;

use lai_contracts::browser_policy::py_repr;
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

/// Python `str(value)` of a JSON value.
pub(crate) fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Python `str()` of an optional (missing = `None`) value.
pub(crate) fn py_str_opt(value: Option<&Value>) -> String {
    py_str(value.unwrap_or(&Value::Null))
}

/// Python `repr()` of a JSON value (strings quoted, `None`, `True`, ...).
pub(crate) fn py_repr_value(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => py_repr(s),
        Some(other) => py_str(other),
        None => "None".to_string(),
    }
}

/// Python truthiness of an optional value.
pub(crate) fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// `value or fallback` (Python).
pub(crate) fn or_value<'a>(
    value: Option<&'a Value>,
    fallback: Option<&'a Value>,
) -> Option<&'a Value> {
    if truthy(value) {
        value
    } else {
        fallback
    }
}

/// `text[:n]` (characters, as Python slices strings).
pub(crate) fn trunc(text: &str, n: usize) -> String {
    match text.char_indices().nth(n) {
        Some((end, _)) => text[..end].to_string(),
        None => text.to_string(),
    }
}

/// Python `int(value)` for what can arrive in a command; `None` where Python would raise.
pub(crate) fn py_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Python's text for an `OSError` from starting a program: `[Errno 2] No such file or
/// directory: '/x'`, with the exception class name (`FileNotFoundError`, ...).
pub(crate) fn os_error(err: &io::Error, path: Option<&str>) -> (&'static str, String) {
    let name = match err.kind() {
        io::ErrorKind::NotFound => "FileNotFoundError",
        io::ErrorKind::PermissionDenied => "PermissionError",
        _ => "OSError",
    };
    let text = match err.raw_os_error() {
        Some(code) => {
            let full = err.to_string();
            let strerror = full
                .strip_suffix(&format!(" (os error {code})"))
                .unwrap_or(&full)
                .to_string();
            match path {
                Some(path) => format!("[Errno {code}] {strerror}: {}", py_repr(path)),
                None => format!("[Errno {code}] {strerror}"),
            }
        }
        None => err.to_string(),
    };
    (name, text)
}

/// One delimited record from a bounded reader.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Record {
    /// The record without its delimiter.
    Data(Vec<u8>),
    /// The stream ended. `partial` holds bytes after the last delimiter.
    Eof { partial: Vec<u8> },
    /// The record grew past the limit (asyncio's `LimitOverrunError`).
    TooLong,
}

/// Reads up to `delim`, refusing records longer than `limit` bytes.
pub(crate) async fn read_record<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    delim: u8,
    limit: usize,
) -> io::Result<Record> {
    let mut out = Vec::new();
    loop {
        let (done, used) = {
            let buf = reader.fill_buf().await?;
            if buf.is_empty() {
                return Ok(Record::Eof { partial: out });
            }
            match buf.iter().position(|&b| b == delim) {
                Some(i) => {
                    out.extend_from_slice(&buf[..i]);
                    (true, i + 1)
                }
                None => {
                    out.extend_from_slice(buf);
                    (false, buf.len())
                }
            }
        };
        reader.consume(used);
        if out.len() > limit {
            return Ok(Record::TooLong);
        }
        if done {
            return Ok(Record::Data(out));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn python_value_helpers() {
        assert_eq!(py_str(&json!(null)), "None");
        assert_eq!(py_str(&json!(true)), "True");
        assert_eq!(py_str(&json!(5)), "5");
        assert_eq!(py_str(&json!("x")), "x");
        assert_eq!(py_repr_value(Some(&json!("it's"))), "\"it's\"");
        assert_eq!(py_repr_value(None), "None");
        assert!(!truthy(Some(&json!(""))) && !truthy(Some(&json!(0))) && truthy(Some(&json!("a"))));
        assert_eq!(trunc("héllo", 2), "hé");
        assert_eq!(trunc("hi", 10), "hi");
        assert_eq!(py_int(&json!(3.9)), Some(3));
        assert_eq!(py_int(&json!("12")), Some(12));
        assert_eq!(py_int(&json!(null)), None);
    }

    #[test]
    fn os_error_reads_like_python() {
        let err = io::Error::from_raw_os_error(2);
        let (name, text) = os_error(&err, Some("/nope"));
        assert_eq!(name, "FileNotFoundError");
        assert_eq!(text, "[Errno 2] No such file or directory: '/nope'");
    }

    #[tokio::test]
    async fn records_are_split_and_limited() {
        let data: &[u8] = b"one\0two\0toolongrecord\0tail";
        let mut reader = tokio::io::BufReader::with_capacity(4, data);
        assert_eq!(
            read_record(&mut reader, 0, 8).await.unwrap(),
            Record::Data(b"one".to_vec())
        );
        assert_eq!(
            read_record(&mut reader, 0, 8).await.unwrap(),
            Record::Data(b"two".to_vec())
        );
        assert_eq!(
            read_record(&mut reader, 0, 8).await.unwrap(),
            Record::TooLong
        );
        let mut reader = tokio::io::BufReader::new(&b"a\nb"[..]);
        assert_eq!(
            read_record(&mut reader, b'\n', 8).await.unwrap(),
            Record::Data(b"a".to_vec())
        );
        assert_eq!(
            read_record(&mut reader, b'\n', 8).await.unwrap(),
            Record::Eof {
                partial: b"b".to_vec()
            }
        );
    }
}
