//! Structured JSON logging with request-id correlation and secret redaction.
//!
//! One JSON object per line with the Python field names: `ts`, `level`, `logger`, `event`, `pid`,
//! `request_id`, `connection_id`, then `fields` (redacted) and `exception` when present.
//!
//! [`JsonLogger`] is also the `log` facade backend: records from any crate become the same lines
//! (`logger` = the record's target, `event` = its message, key-values = `fields`).

use std::fmt::Display;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once};

use chrono::Utc;
use lai_contracts::base::{JsonMap, JsonValue};
use lai_contracts::config::{LogLevel, LoggingConfig};
use lai_contracts::errors::{LaiError, LaiResult};
use lai_contracts::settings::looks_like_secret_key;
use log::kv::{self, VisitSource};
use log::{Level, LevelFilter, Log, Metadata, Record};

use crate::correlation;

pub const REDACTED: &str = "[REDACTED]";
pub const LOG_FILE_NAME: &str = "core.log";

/// Recursively replace values whose key looks like a secret.
pub fn redact(value: &JsonValue) -> JsonValue {
    match value {
        JsonValue::Object(map) => JsonValue::Object(redact_map(map)),
        JsonValue::Array(items) => JsonValue::Array(items.iter().map(redact).collect()),
        other => other.clone(),
    }
}

pub fn redact_map(map: &JsonMap) -> JsonMap {
    map.iter()
        .map(|(k, v)| {
            let value = if looks_like_secret_key(k) {
                JsonValue::String(REDACTED.into())
            } else {
                redact(v)
            };
            (k.clone(), value)
        })
        .collect()
}

/// Python `logging` level names.
pub fn level_name(level: Level) -> &'static str {
    match level {
        Level::Error => "ERROR",
        Level::Warn => "WARNING",
        Level::Info => "INFO",
        Level::Debug | Level::Trace => "DEBUG",
    }
}

pub fn level_filter(level: LogLevel) -> LevelFilter {
    match level {
        LogLevel::Debug => LevelFilter::Debug,
        LogLevel::Info => LevelFilter::Info,
        LogLevel::Warning => LevelFilter::Warn,
        LogLevel::Error => LevelFilter::Error,
    }
}

/// The `exception` object of a log line (Python `exc_info`).
#[derive(Clone, Debug, PartialEq)]
pub struct ExceptionInfo {
    pub type_name: String,
    pub message: String,
    pub traceback: String,
}

impl ExceptionInfo {
    pub fn new(type_name: impl Into<String>, message: impl Display) -> Self {
        let type_name = type_name.into();
        let message = message.to_string();
        let traceback = format!("{type_name}: {message}\n");
        Self {
            type_name,
            message,
            traceback,
        }
    }

    pub fn from_lai_error(err: &LaiError) -> Self {
        Self::new(format!("{:?}Error", err.kind), &err.message)
    }
}

/// Format one log line (Python `JsonFormatter.format`). Correlation ids come from the current
/// task's scope.
pub fn format_line(
    level: Level,
    logger: &str,
    event: &str,
    fields: Option<&JsonMap>,
    exception: Option<&ExceptionInfo>,
) -> String {
    let c = correlation::current();
    let mut entry = JsonMap::new();
    let ts = Utc::now().format("%Y-%m-%dT%H:%M:%S%.6f+00:00").to_string();
    entry.insert("ts".into(), ts.into());
    entry.insert("level".into(), level_name(level).into());
    entry.insert("logger".into(), logger.into());
    entry.insert("event".into(), event.into());
    entry.insert("pid".into(), std::process::id().into());
    entry.insert("request_id".into(), c.request_id.into());
    entry.insert("connection_id".into(), c.connection_id.into());
    if let Some(fields) = fields {
        entry.insert("fields".into(), JsonValue::Object(redact_map(fields)));
    }
    if let Some(exc) = exception {
        let mut e = JsonMap::new();
        e.insert("type".into(), exc.type_name.clone().into());
        e.insert("message".into(), exc.message.clone().into());
        e.insert("traceback".into(), exc.traceback.clone().into());
        entry.insert("exception".into(), JsonValue::Object(e));
    }
    JsonValue::Object(entry).to_string()
}

// --------------------------------------------------------------------------- handlers

/// Size-rotating log file (Python `RotatingFileHandler`). Every file is created 0600.
struct RotatingFile {
    path: PathBuf,
    file: File,
    max_bytes: u64,
    backup_count: u32,
}

fn open_private(path: &Path) -> std::io::Result<File> {
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

impl RotatingFile {
    fn open(path: PathBuf, max_bytes: u64, backup_count: u32) -> std::io::Result<Self> {
        let file = open_private(&path)?;
        Ok(Self {
            path,
            file,
            max_bytes,
            backup_count,
        })
    }

    fn backup_name(&self, n: u32) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(format!(".{n}"));
        PathBuf::from(name)
    }

    fn rollover(&mut self) -> std::io::Result<()> {
        if self.backup_count > 0 {
            for i in (1..self.backup_count).rev() {
                let src = self.backup_name(i);
                if src.exists() {
                    let dst = self.backup_name(i + 1);
                    let _ = fs::remove_file(&dst);
                    fs::rename(&src, &dst)?;
                }
            }
            let first = self.backup_name(1);
            let _ = fs::remove_file(&first);
            fs::rename(&self.path, &first)?;
            self.file = open_private(&self.path)?;
        } else {
            self.file.set_len(0)?;
        }
        Ok(())
    }

    fn write_line(&mut self, line: &str) -> std::io::Result<()> {
        let len = line.len() as u64 + 1;
        if self.max_bytes > 0 {
            let size = self.file.metadata().map(|m| m.len()).unwrap_or(0);
            if size > 0 && size + len >= self.max_bytes {
                self.rollover()?;
            }
        }
        self.file.write_all(line.as_bytes())?;
        self.file.write_all(b"\n")
    }
}

struct Handlers {
    level: LevelFilter,
    stderr: bool,
    file: Option<RotatingFile>,
}

/// The process-wide JSON-lines backend (installed as the `log` logger).
pub struct JsonLogger {
    handlers: Mutex<Handlers>,
}

static LOGGER: JsonLogger = JsonLogger {
    handlers: Mutex::new(Handlers {
        level: LevelFilter::Off,
        stderr: false,
        file: None,
    }),
};
static INSTALL: Once = Once::new();

impl JsonLogger {
    pub fn global() -> &'static JsonLogger {
        &LOGGER
    }

    fn enabled_level(&self, level: Level) -> bool {
        let handlers = self.handlers.lock().unwrap_or_else(|e| e.into_inner());
        level <= handlers.level && (handlers.stderr || handlers.file.is_some())
    }

    fn write(&self, line: &str) {
        let mut handlers = self.handlers.lock().unwrap_or_else(|e| e.into_inner());
        if handlers.stderr {
            let mut err = std::io::stderr().lock();
            let _ = writeln!(err, "{line}");
        }
        if let Some(file) = handlers.file.as_mut() {
            let _ = file.write_line(line);
        }
    }

    /// Emit one structured line if `level` is enabled.
    pub fn emit(
        &self,
        level: Level,
        logger: &str,
        event: &str,
        fields: Option<&JsonMap>,
        exception: Option<&ExceptionInfo>,
    ) {
        if !self.enabled_level(level) {
            return;
        }
        self.write(&format_line(level, logger, event, fields, exception));
    }
}

struct FieldCollector(JsonMap);

impl<'kvs> VisitSource<'kvs> for FieldCollector {
    fn visit_pair(&mut self, key: kv::Key<'kvs>, value: kv::Value<'kvs>) -> Result<(), kv::Error> {
        self.0.insert(key.as_str().to_string(), kv_to_json(&value));
        Ok(())
    }
}

fn kv_to_json(value: &kv::Value<'_>) -> JsonValue {
    if let Some(b) = value.to_bool() {
        return b.into();
    }
    if let Some(i) = value.to_i64() {
        return i.into();
    }
    if let Some(u) = value.to_u64() {
        return u.into();
    }
    if let Some(f) = value.to_f64() {
        return serde_json::Number::from_f64(f)
            .map(JsonValue::Number)
            .unwrap_or_else(|| JsonValue::String(f.to_string()));
    }
    if let Some(s) = value.to_borrowed_str() {
        return s.into();
    }
    let text = value.to_string();
    if text == "None" {
        return JsonValue::Null;
    }
    text.into()
}

impl Log for JsonLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.enabled_level(metadata.level())
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled_level(record.level()) {
            return;
        }
        let mut collector = FieldCollector(JsonMap::new());
        let _ = record.key_values().visit(&mut collector);
        let fields = (!collector.0.is_empty()).then_some(collector.0);
        let event = record.args().to_string();
        self.write(&format_line(
            record.level(),
            record.target(),
            &event,
            fields.as_ref(),
            None,
        ));
    }

    fn flush(&self) {
        let mut handlers = self.handlers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(file) = handlers.file.as_mut() {
            let _ = file.file.flush();
        }
        let _ = std::io::stderr().flush();
    }
}

/// Install the JSON handlers (idempotent: replaces the previous configuration).
///
/// The first call also registers [`JsonLogger`] as the `log` facade's logger.
pub fn configure_logging(config: &LoggingConfig, log_dir: Option<&Path>) -> LaiResult<()> {
    let file = match (config.file, log_dir) {
        (true, Some(dir)) => {
            let path = dir.join(LOG_FILE_NAME);
            let rotating = RotatingFile::open(
                path.clone(),
                config.file_max_bytes.max(0) as u64,
                config.file_backup_count.max(0) as u32,
            )
            .map_err(|e| {
                LaiError::config("could not open the log file")
                    .detail("path", path.display().to_string())
                    .detail("error", e.to_string())
            })?;
            Some(rotating)
        }
        _ => None,
    };
    let level = level_filter(config.level);
    {
        let mut handlers = LOGGER.handlers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = handlers.file.as_mut() {
            let _ = old.file.flush();
        }
        *handlers = Handlers {
            level,
            stderr: config.stderr,
            file,
        };
    }
    INSTALL.call_once(|| {
        let _ = log::set_logger(&LOGGER);
    });
    log::set_max_level(level);
    Ok(())
}

/// Log `event` with structured `fields` (Python `log_event(logger, level, event, **fields)`).
pub fn log_event(logger: &str, level: Level, event: &str, fields: JsonMap) {
    LOGGER.emit(level, logger, event, Some(&fields), None);
}

/// Log `event` with an exception (Python `logger.exception(event)`), at ERROR level.
pub fn log_exception(
    logger: &str,
    event: &str,
    exception: &ExceptionInfo,
    fields: Option<JsonMap>,
) {
    LOGGER.emit(
        Level::Error,
        logger,
        event,
        fields.as_ref(),
        Some(exception),
    );
}

/// Build a [`JsonMap`] for [`log_event`]: `fields!{"a" => 1, "b" => "x"}`.
#[macro_export]
macro_rules! fields {
    () => { ::lai_contracts::base::JsonMap::new() };
    ($($key:expr => $value:expr),+ $(,)?) => {{
        let mut map = ::lai_contracts::base::JsonMap::new();
        $( map.insert(($key).to_string(), ::serde_json::json!($value)); )+
        map
    }};
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use lai_contracts::correlation::Correlation;
    use serde_json::json;

    use super::*;

    fn parse(line: &str) -> JsonValue {
        serde_json::from_str(line).unwrap()
    }

    #[test]
    fn json_lines_with_request_id() {
        let line = correlation::sync_scope(
            Correlation {
                request_id: Some("rid-123".into()),
                connection_id: None,
            },
            || {
                format_line(
                    Level::Info,
                    "t",
                    "ipc.test",
                    Some(&fields! {"a" => 1}),
                    None,
                )
            },
        );
        let entry = parse(&line);
        assert_eq!(entry["event"], "ipc.test");
        assert_eq!(entry["request_id"], "rid-123");
        assert_eq!(entry["connection_id"], JsonValue::Null);
        assert_eq!(entry["fields"], json!({"a": 1}));
        assert_eq!(entry["level"], "INFO");
        assert!(entry["ts"].as_str().unwrap().ends_with("+00:00"));
        let keys: Vec<&String> = entry.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "ts",
                "level",
                "logger",
                "event",
                "pid",
                "request_id",
                "connection_id",
                "fields"
            ]
        );
    }

    #[test]
    fn secrets_redacted() {
        let fields = fields! {"token" => "abc", "nested" => json!({"api_key": "k"}), "ok" => "v"};
        let entry = parse(&format_line(Level::Info, "t", "x", Some(&fields), None));
        assert_eq!(
            entry["fields"],
            json!({"token": "[REDACTED]", "nested": {"api_key": "[REDACTED]"}, "ok": "v"})
        );
        assert_eq!(
            redact(&json!([{"password": 1}])),
            json!([{"password": "[REDACTED]"}])
        );
    }

    #[test]
    fn exception_serialized() {
        let exc = ExceptionInfo::new("ValueError", "bad");
        let entry = parse(&format_line(Level::Error, "t", "err", None, Some(&exc)));
        assert_eq!(entry["exception"]["type"], "ValueError");
        assert_eq!(entry["exception"]["message"], "bad");
        assert!(entry.get("fields").is_none());
    }

    #[test]
    fn rotation_keeps_backups_private() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("r.log");
        let mut file = RotatingFile::open(path.clone(), 64, 2).unwrap();
        for i in 0..20 {
            file.write_line(&format!("line number {i:04} ........"))
                .unwrap();
        }
        assert!(tmp.path().join("r.log.1").exists());
        assert!(tmp.path().join("r.log.2").exists());
        assert!(!tmp.path().join("r.log.3").exists());
        for name in ["r.log", "r.log.1", "r.log.2"] {
            let mode = fs::metadata(tmp.path().join(name)).unwrap().mode() & 0o777;
            assert_eq!(mode, 0o600, "{name}");
        }
    }

    /// The only test touching the global logger (configure / facade / file).
    #[test]
    fn configure_logging_file_is_private_and_facade_lands_there() {
        let tmp = tempfile::tempdir().unwrap();
        let config = LoggingConfig {
            stderr: false,
            file: true,
            level: LogLevel::Debug,
            ..LoggingConfig::default()
        };
        configure_logging(&config, Some(tmp.path())).unwrap();
        log_event(
            "lai_core.test",
            Level::Info,
            "hello.file",
            fields! {"n" => 2},
        );
        log::info!(target: "other_crate", n = 3, secret = "s"; "facade.event");
        log::trace!("dropped.trace");
        log::logger().flush();
        let path = tmp.path().join("core.log");
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<JsonValue> = text.lines().map(parse).collect();
        assert!(lines
            .iter()
            .any(|e| e["event"] == "hello.file" && e["fields"] == json!({"n": 2})));
        assert!(lines.iter().any(|e| e["event"] == "facade.event"
            && e["logger"] == "other_crate"
            && e["fields"] == json!({"n": 3, "secret": "[REDACTED]"})));
        assert!(!text.contains("dropped.trace"));
        configure_logging(
            &LoggingConfig {
                stderr: false,
                file: false,
                ..LoggingConfig::default()
            },
            None,
        )
        .unwrap();
        log_event("lai_core.test", Level::Info, "after.reset", JsonMap::new());
        assert!(!fs::read_to_string(&path).unwrap().contains("after.reset"));
    }
}
