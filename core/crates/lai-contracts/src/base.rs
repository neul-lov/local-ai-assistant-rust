//! Base types used by all contract models.
//!
//! Wire models are closed (`deny_unknown_fields`) and strictly typed: serde never coerces a string
//! into a number or a number into a bool, which mirrors the Python core's `StrictModel`.

use std::fmt;
use std::ops::Deref;

use chrono::{DateTime, FixedOffset, SecondsFormat, Timelike, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Any JSON value (Pydantic `JsonValue`).
pub type JsonValue = serde_json::Value;
/// A JSON object (Pydantic `dict[str, JsonValue]`), insertion ordered.
pub type JsonMap = serde_json::Map<String, JsonValue>;

/// A timezone-aware instant, always kept in UTC.
///
/// Serialized exactly like Pydantic v2 serializes an aware UTC `datetime`:
/// `2026-12-18T09:30:15.123456Z` (microseconds; the fraction is omitted when it is zero).
/// Parsing accepts any RFC 3339 timestamp *with* an offset; naive timestamps are rejected.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(pub DateTime<Utc>);

impl Timestamp {
    pub fn now() -> Self {
        Self::from(Utc::now())
    }

    pub fn inner(&self) -> DateTime<Utc> {
        self.0
    }

    /// Pydantic's wire form.
    pub fn to_wire(&self) -> String {
        let dt = self.0;
        if dt.nanosecond() / 1000 == 0 {
            dt.to_rfc3339_opts(SecondsFormat::Secs, true)
        } else {
            dt.to_rfc3339_opts(SecondsFormat::Micros, true)
        }
    }

    /// Parse an RFC 3339 / ISO 8601 timestamp that carries an explicit offset.
    pub fn parse(text: &str) -> Result<Self, String> {
        let normalized = text.trim().replacen(' ', "T", 1);
        DateTime::<FixedOffset>::parse_from_rfc3339(&normalized)
            .map(|dt| Timestamp::from(dt.with_timezone(&Utc)))
            .map_err(|e| format!("invalid timezone-aware timestamp {text:?}: {e}"))
    }

    pub fn timestamp_seconds(&self) -> f64 {
        self.0.timestamp() as f64 + f64::from(self.0.timestamp_subsec_micros()) / 1e6
    }

    pub fn from_unix(seconds: f64) -> Self {
        let secs = seconds.floor() as i64;
        let micros = ((seconds - secs as f64) * 1e6).round() as u32;
        Self::from(
            DateTime::<Utc>::from_timestamp(secs, micros.min(999_999) * 1000).unwrap_or_default(),
        )
    }

    pub fn plus_seconds(&self, seconds: f64) -> Self {
        Self::from(self.0 + chrono::Duration::microseconds((seconds * 1e6).round() as i64))
    }

    pub fn seconds_since(&self, earlier: &Timestamp) -> f64 {
        (self.0 - earlier.0).num_microseconds().unwrap_or(i64::MAX) as f64 / 1e6
    }
}

impl From<DateTime<Utc>> for Timestamp {
    /// Truncates to microseconds, the precision Python keeps.
    fn from(dt: DateTime<Utc>) -> Self {
        let micros = dt.nanosecond() / 1000 * 1000;
        Self(dt.with_nanosecond(micros).unwrap_or(dt))
    }
}

impl Deref for Timestamp {
    type Target = DateTime<Utc>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl fmt::Debug for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_wire())
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_wire())
    }
}

impl Serialize for Timestamp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_wire())
    }
}

impl<'de> Deserialize<'de> for Timestamp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Timestamp::parse(&text).map_err(serde::de::Error::custom)
    }
}

/// Timezone-aware current UTC time.
pub fn utc_now() -> Timestamp {
    Timestamp::now()
}

/// A boolean that can hold only one value (Pydantic `Literal[True]` / `Literal[False]`).
///
/// Serializes as that value; deserializing the other value is an error.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ConstBool<const B: bool>;

/// `Literal[True]`.
pub type LiteralTrue = ConstBool<true>;
/// `Literal[False]`.
pub type LiteralFalse = ConstBool<false>;

impl<const B: bool> ConstBool<B> {
    pub const VALUE: bool = B;
}

impl<const B: bool> Serialize for ConstBool<B> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(B)
    }
}

impl<'de, const B: bool> Deserialize<'de> for ConstBool<B> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = bool::deserialize(deserializer)?;
        if value == B {
            Ok(ConstBool)
        } else {
            Err(serde::de::Error::custom(format!(
                "expected the literal {B}"
            )))
        }
    }
}

/// `true` for serde `skip_serializing_if` helpers.
pub fn is_false(value: &bool) -> bool {
    !*value
}

/// Build a JSON object from `(key, value)` pairs.
#[macro_export]
macro_rules! json_map {
    () => { $crate::base::JsonMap::new() };
    ($($key:expr => $value:expr),+ $(,)?) => {{
        let mut map = $crate::base::JsonMap::new();
        $( map.insert(($key).to_string(), ::serde_json::json!($value)); )+
        map
    }};
}

/// Implements `as_str`, `Display`, `FromStr` and the list of values for a string enum whose serde
/// names are given explicitly (Python `StrEnum`).
#[macro_export]
macro_rules! str_enum {
    ($(#[$meta:meta])* $vis:vis enum $name:ident { $($(#[$vmeta:meta])* $variant:ident = $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, ::serde::Serialize, ::serde::Deserialize)]
        $vis enum $name {
            $($(#[$vmeta])* #[serde(rename = $text)] $variant),+
        }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            pub fn as_str(&self) -> &'static str {
                match self { $($name::$variant => $text),+ }
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl ::std::str::FromStr for $name {
            type Err = String;
            fn from_str(text: &str) -> Result<Self, Self::Err> {
                match text {
                    $($text => Ok($name::$variant),)+
                    other => Err(format!("invalid {} value {:?}", stringify!($name), other)),
                }
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_wire_form_matches_pydantic() {
        let ts = Timestamp::parse("2026-12-18T09:30:15.123456Z").unwrap();
        assert_eq!(ts.to_wire(), "2026-12-18T09:30:15.123456Z");
        let ts = Timestamp::parse("2026-12-18T18:30:15+09:00").unwrap();
        assert_eq!(ts.to_wire(), "2026-12-18T09:30:15Z");
        let ts = Timestamp::parse("2026-12-18T09:30:15.1Z").unwrap();
        assert_eq!(ts.to_wire(), "2026-12-18T09:30:15.100000Z");
        assert!(Timestamp::parse("2026-12-18T09:30:15").is_err());
    }

    #[test]
    fn const_bool_accepts_only_its_value() {
        assert_eq!(
            serde_json::to_string(&LiteralTrue::default()).unwrap(),
            "true"
        );
        assert!(serde_json::from_str::<LiteralTrue>("true").is_ok());
        assert!(serde_json::from_str::<LiteralTrue>("false").is_err());
        assert!(serde_json::from_str::<LiteralFalse>("false").is_ok());
    }
}
