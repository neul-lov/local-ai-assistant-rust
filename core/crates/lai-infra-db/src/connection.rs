//! Opening SQLite connections with verified safety pragmas.

use std::path::Path;
use std::time::Duration;

use lai_contracts::config::DatabaseConfig;
use lai_contracts::storage::PragmaReport;
use lai_contracts::LaiError;
use rusqlite::Connection;

/// Compiled statements kept for the next use: about as many as one chat turn, an agent step and the
/// app's lists use together (a few KB each).
const STATEMENT_CACHE: usize = 64;

/// Features of the SQLite build the core relies on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqliteCapabilities {
    pub sqlite_version: String,
    pub fts5: bool,
    pub json1: bool,
}

/// Probe features by actually using them (compile options alone can mislead).
pub fn detect_capabilities(conn: &Connection) -> SqliteCapabilities {
    let fts5 = conn
        .execute_batch("CREATE VIRTUAL TABLE temp.__lai_fts5_probe USING fts5(x)")
        .and_then(|_| conn.execute_batch("DROP TABLE temp.__lai_fts5_probe"))
        .is_ok();
    let json1 = conn
        .query_row("SELECT json_valid('{}')", [], |r| r.get::<_, i64>(0))
        .is_ok();
    SqliteCapabilities {
        sqlite_version: rusqlite::version().to_string(),
        fts5,
        json1,
    }
}

/// Why opening or checking a connection failed.
#[derive(Debug)]
pub enum OpenError {
    /// An SQLite error (`sqlite3.Error`); may mean the file is corrupt.
    Sqlite(rusqlite::Error),
    /// A deliberate core error (`StorageError`, `DatabaseCorruptError`).
    Lai(LaiError),
}

impl From<rusqlite::Error> for OpenError {
    fn from(err: rusqlite::Error) -> Self {
        OpenError::Sqlite(err)
    }
}

impl From<LaiError> for OpenError {
    fn from(err: LaiError) -> Self {
        OpenError::Lai(err)
    }
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenError::Sqlite(e) => write!(f, "{e}"),
            OpenError::Lai(e) => write!(f, "{}", e.message),
        }
    }
}

/// Open `path` (rusqlite never opens implicit transactions; every write path uses explicit
/// `BEGIN IMMEDIATE ... COMMIT`) and apply/verify pragmas.
pub fn open_connection(path: &Path, config: &DatabaseConfig) -> Result<Connection, OpenError> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_millis(config.busy_timeout_ms.max(0) as u64))?;
    apply_pragmas(&conn, config)?;
    conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE);
    Ok(conn)
}

pub fn apply_pragmas(
    conn: &Connection,
    config: &DatabaseConfig,
) -> Result<PragmaReport, OpenError> {
    conn.execute_batch("PRAGMA foreign_keys = ON")?;
    conn.execute_batch(&format!("PRAGMA busy_timeout = {}", config.busy_timeout_ms))?;
    let mode: Option<String> = conn
        .query_row("PRAGMA journal_mode = WAL", [], |r| r.get::<_, String>(0))
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?;
    conn.execute_batch(&format!(
        "PRAGMA synchronous = {}",
        config.synchronous.as_str()
    ))?;
    let report = read_pragmas(conn)?;
    if !report.foreign_keys {
        return Err(LaiError::storage("PRAGMA foreign_keys could not be enabled").into());
    }
    if mode.map(|m| m.to_lowercase()).as_deref() != Some("wal") || report.journal_mode != "wal" {
        return Err(LaiError::storage("journal_mode=WAL could not be enabled")
            .detail("journal_mode", report.journal_mode.clone())
            .into());
    }
    if report.synchronous != config.synchronous.as_str() {
        return Err(LaiError::storage("PRAGMA synchronous not applied")
            .detail("expected", config.synchronous.as_str())
            .detail("actual", report.synchronous.clone())
            .into());
    }
    if report.busy_timeout_ms != config.busy_timeout_ms {
        return Err(LaiError::storage("PRAGMA busy_timeout not applied").into());
    }
    Ok(report)
}

fn synchronous_name(value: i64) -> String {
    match value {
        0 => "OFF".into(),
        1 => "NORMAL".into(),
        2 => "FULL".into(),
        3 => "EXTRA".into(),
        other => other.to_string(),
    }
}

pub fn read_pragmas(conn: &Connection) -> Result<PragmaReport, OpenError> {
    fn scalar(conn: &Connection, sql: &str) -> Result<rusqlite::types::Value, OpenError> {
        match conn.query_row(sql, [], |r| r.get::<_, rusqlite::types::Value>(0)) {
            Ok(v) => Ok(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                Err(LaiError::storage(format!("{sql} returned no row")).into())
            }
            Err(e) => Err(e.into()),
        }
    }
    fn as_text(v: rusqlite::types::Value) -> String {
        match v {
            rusqlite::types::Value::Text(t) => t,
            rusqlite::types::Value::Integer(i) => i.to_string(),
            rusqlite::types::Value::Real(f) => f.to_string(),
            other => format!("{other:?}"),
        }
    }
    fn as_int(v: rusqlite::types::Value) -> i64 {
        match v {
            rusqlite::types::Value::Integer(i) => i,
            rusqlite::types::Value::Text(t) => t.parse().unwrap_or(0),
            _ => 0,
        }
    }
    let sync = as_int(scalar(conn, "PRAGMA synchronous")?);
    Ok(PragmaReport {
        journal_mode: as_text(scalar(conn, "PRAGMA journal_mode")?).to_lowercase(),
        foreign_keys: as_int(scalar(conn, "PRAGMA foreign_keys")?) != 0,
        synchronous: synchronous_name(sync),
        busy_timeout_ms: as_int(scalar(conn, "PRAGMA busy_timeout")?),
    })
}
