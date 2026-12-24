//! Small helpers shared by the stores: timestamps in the Python core's storage format, SQLite error
//! mapping, explicit transactions and dynamic parameter lists.

use chrono::{SecondsFormat, Timelike};
use lai_contracts::{JsonValue, LaiError, LaiResult, Timestamp};
use rusqlite::types::Value;
use rusqlite::{Connection, ErrorCode};
use uuid::Uuid;

/// `value.astimezone(UTC).isoformat()`: `2026-12-18T09:30:15.123456+00:00`, the fraction omitted
/// when it is zero (exactly what the Python core stores).
pub fn iso(ts: &Timestamp) -> String {
    let dt = ts.inner();
    let fmt = if dt.nanosecond() / 1000 == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    dt.to_rfc3339_opts(fmt, false)
}

/// `iso` of an optional timestamp.
pub fn iso_opt(ts: Option<&Timestamp>) -> Option<String> {
    ts.map(iso)
}

/// `iso(utc_now())`.
pub fn now_iso() -> String {
    iso(&Timestamp::now())
}

/// `datetime.fromisoformat(text)` for a stored timestamp.
pub fn parse_ts(text: &str) -> LaiResult<Timestamp> {
    Timestamp::parse(text).map_err(|e| LaiError::internal(format!("bad stored timestamp: {e}")))
}

/// [`parse_ts`] of a nullable column.
pub fn parse_ts_opt(text: Option<String>) -> LaiResult<Option<Timestamp>> {
    text.as_deref().map(parse_ts).transpose()
}

/// `UUID(str(value))` of a stored id.
pub fn parse_uuid(text: &str) -> LaiResult<Uuid> {
    Uuid::parse_str(text).map_err(|e| LaiError::internal(format!("bad stored uuid {text:?}: {e}")))
}

/// [`parse_uuid`] of a nullable column (an empty string also reads as `None`).
pub fn parse_uuid_opt(text: Option<String>) -> LaiResult<Option<Uuid>> {
    match text {
        Some(t) if !t.is_empty() => parse_uuid(&t).map(Some),
        _ => Ok(None),
    }
}

/// Parse a stored string enum value (`Enum(value)` in Python).
pub fn parse_enum<T: std::str::FromStr<Err = String>>(text: &str) -> LaiResult<T> {
    text.parse::<T>().map_err(LaiError::internal)
}

/// `json.loads` of a stored JSON column.
pub fn parse_json(text: &str) -> LaiResult<JsonValue> {
    serde_json::from_str(text).map_err(|e| LaiError::internal(format!("bad stored JSON: {e}")))
}

/// An SQLite error that the Python core let propagate (the IPC layer reports it as an internal
/// error). The SQLite message is kept in the details.
pub fn db_error(err: rusqlite::Error) -> LaiError {
    LaiError::internal(format!("sqlite error: {err}")).detail("error", err.to_string())
}

/// `StorageError(message, details={"error": str(exc)})`.
pub fn storage_error(message: &str, err: &rusqlite::Error) -> LaiError {
    LaiError::storage(message).detail("error", err.to_string())
}

/// Map `rusqlite::Result` into `LaiResult` with [`db_error`].
pub trait SqlResultExt<T> {
    fn db(self) -> LaiResult<T>;
}

impl<T> SqlResultExt<T> for rusqlite::Result<T> {
    fn db(self) -> LaiResult<T> {
        self.map_err(db_error)
    }
}

/// `execute` and `query_row` that keep the compiled statement for the next call (rusqlite's own
/// compile the SQL text again every time, which costs more than running most of these statements).
/// Bound values are cleared when a statement goes back to the cache.
pub trait CachedSql {
    fn execute_cached<P: rusqlite::Params>(&self, sql: &str, params: P) -> rusqlite::Result<usize>;

    fn query_row_cached<T, P, F>(&self, sql: &str, params: P, f: F) -> rusqlite::Result<T>
    where
        P: rusqlite::Params,
        F: FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>;
}

impl CachedSql for Connection {
    fn execute_cached<P: rusqlite::Params>(&self, sql: &str, params: P) -> rusqlite::Result<usize> {
        self.prepare_cached(sql)?.execute(params)
    }

    fn query_row_cached<T, P, F>(&self, sql: &str, params: P, f: F) -> rusqlite::Result<T>
    where
        P: rusqlite::Params,
        F: FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    {
        self.prepare_cached(sql)?.query_row(params, f)
    }
}

/// The SQLite primary result code of an error, if it came from SQLite.
pub fn sqlite_code(err: &rusqlite::Error) -> Option<ErrorCode> {
    match err {
        rusqlite::Error::SqliteFailure(e, _) => Some(e.code),
        _ => None,
    }
}

/// `sqlite3.IntegrityError`: a constraint (CHECK, UNIQUE, FOREIGN KEY, trigger RAISE(ABORT)) failed.
pub fn is_constraint(err: &rusqlite::Error) -> bool {
    sqlite_code(err) == Some(ErrorCode::ConstraintViolation)
}

/// Explicit `BEGIN IMMEDIATE` transaction; rolls back on any error.
pub fn transaction<T>(
    conn: &Connection,
    f: impl FnOnce(&Connection) -> LaiResult<T>,
) -> LaiResult<T> {
    conn.execute_batch("BEGIN IMMEDIATE").db()?;
    match f(conn) {
        Ok(value) => {
            if let Err(e) = conn.execute_batch("COMMIT") {
                if !conn.is_autocommit() {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                return Err(db_error(e));
            }
            Ok(value)
        }
        Err(err) => {
            if !conn.is_autocommit() {
                let _ = conn.execute_batch("ROLLBACK");
            }
            Err(err)
        }
    }
}

/// `','.join('?' * n)`.
pub fn marks(n: usize) -> String {
    vec!["?"; n].join(",")
}

/// A dynamic parameter list.
#[derive(Default)]
pub struct Params(pub Vec<Value>);

impl Params {
    pub fn new() -> Self {
        Self(Vec::new())
    }
    pub fn text(&mut self, v: impl Into<String>) -> &mut Self {
        self.0.push(Value::Text(v.into()));
        self
    }
    pub fn int(&mut self, v: i64) -> &mut Self {
        self.0.push(Value::Integer(v));
        self
    }
    pub fn real(&mut self, v: f64) -> &mut Self {
        self.0.push(Value::Real(v));
        self
    }
    pub fn opt_text(&mut self, v: Option<String>) -> &mut Self {
        self.0.push(v.map(Value::Text).unwrap_or(Value::Null));
        self
    }
    pub fn null(&mut self) -> &mut Self {
        self.0.push(Value::Null);
        self
    }
    pub fn push(&mut self, v: Value) -> &mut Self {
        self.0.push(v);
        self
    }
    pub fn as_params(&self) -> rusqlite::ParamsFromIter<std::slice::Iter<'_, Value>> {
        rusqlite::params_from_iter(self.0.iter())
    }
}

/// Integer parameters for an `IN (...)` list.
pub fn int_params(values: &[i64]) -> rusqlite::ParamsFromIter<impl Iterator<Item = i64> + '_> {
    rusqlite::params_from_iter(values.iter().copied())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_matches_python_isoformat() {
        let ts = Timestamp::parse("2026-12-18T09:30:15.123456Z").unwrap();
        assert_eq!(iso(&ts), "2026-12-18T09:30:15.123456+00:00");
        let ts = Timestamp::parse("2026-12-18T09:30:15Z").unwrap();
        assert_eq!(iso(&ts), "2026-12-18T09:30:15+00:00");
        assert_eq!(parse_ts(&iso(&ts)).unwrap(), ts);
    }
}
