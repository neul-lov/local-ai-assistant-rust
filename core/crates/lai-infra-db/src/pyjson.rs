//! `json.dumps` with Python's default formatting, so rows written by the Rust core are
//! byte-identical to rows the Python core writes (`", "` / `": "` separators, `ensure_ascii`,
//! `sort_keys`, float `repr`).

use lai_contracts::JsonValue;

/// Options of `json.dumps`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Dumps {
    pub ensure_ascii: bool,
    pub sort_keys: bool,
}

impl Dumps {
    /// `json.dumps(value)` (ASCII-escaped, insertion order).
    pub const DEFAULT: Dumps = Dumps {
        ensure_ascii: true,
        sort_keys: false,
    };
    /// `json.dumps(value, ensure_ascii=False)`.
    pub const UNICODE: Dumps = Dumps {
        ensure_ascii: false,
        sort_keys: false,
    };
    /// `json.dumps(value, ensure_ascii=False, sort_keys=True)`.
    pub const UNICODE_SORTED: Dumps = Dumps {
        ensure_ascii: false,
        sort_keys: true,
    };
}

/// Serialize like Python's `json.dumps(value, **options)`.
pub fn dumps(value: &JsonValue, options: Dumps) -> String {
    let mut out = String::new();
    write_value(&mut out, value, options);
    out
}

fn write_value(out: &mut String, value: &JsonValue, options: Dumps) {
    match value {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else {
                out.push_str(&float_repr(n.as_f64().unwrap_or(f64::NAN)));
            }
        }
        JsonValue::String(s) => write_string(out, s, options.ensure_ascii),
        JsonValue::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_value(out, item, options);
            }
            out.push(']');
        }
        JsonValue::Object(map) => {
            out.push('{');
            let mut entries: Vec<(&String, &JsonValue)> = map.iter().collect();
            if options.sort_keys {
                // Python compares str by code point, which is UTF-8 byte order.
                entries.sort_by(|a, b| a.0.cmp(b.0));
            }
            for (i, (key, item)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_string(out, key, options.ensure_ascii);
                out.push_str(": ");
                write_value(out, item, options);
            }
            out.push('}');
        }
    }
}

fn write_string(out: &mut String, s: &str, ensure_ascii: bool) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if ensure_ascii && (c as u32) > 0x7e => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{:04x}", unit));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Python's `float.__repr__` (shortest round-trip digits; scientific outside 1e-4 ..< 1e16).
pub fn float_repr(value: f64) -> String {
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
    // Rust's `{:e}` gives the shortest round-trip digits, e.g. "1.2345e-5".
    let sci = format!("{:e}", value);
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let negative = mantissa.starts_with('-');
    let digits: String = mantissa.chars().filter(|c| c.is_ascii_digit()).collect();
    let sign = if negative { "-" } else { "" };
    if (-4..16).contains(&exp) {
        let point = exp + 1; // position of the decimal point within `digits`
        let body = if point <= 0 {
            format!("0.{}{}", "0".repeat((-point) as usize), digits)
        } else if (point as usize) >= digits.len() {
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
            digits.clone()
        };
        let exp_sign = if exp < 0 { "-" } else { "+" };
        format!("{sign}{mant}e{exp_sign}{:02}", exp.abs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn matches_python_formatting() {
        let value = json!({"b": [1, 2.5, null, true], "a": "커피\n\"q\""});
        assert_eq!(
            dumps(&value, Dumps::DEFAULT),
            r#"{"b": [1, 2.5, null, true], "a": "\ucee4\ud53c\n\"q\""}"#
        );
        assert_eq!(
            dumps(&value, Dumps::UNICODE_SORTED),
            "{\"a\": \"커피\\n\\\"q\\\"\", \"b\": [1, 2.5, null, true]}"
        );
        assert_eq!(dumps(&json!("😀"), Dumps::DEFAULT), r#""\ud83d\ude00""#);
    }

    #[test]
    fn float_repr_matches_python() {
        for (value, text) in [
            (1.0, "1.0"),
            (0.1, "0.1"),
            (0.7, "0.7"),
            (1e16, "1e+16"),
            (1.5e16, "1.5e+16"),
            (123456789012345.6, "123456789012345.6"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (-2.5e-7, "-2.5e-07"),
            (100.0, "100.0"),
        ] {
            assert_eq!(float_repr(value), text, "{value}");
        }
    }
}
