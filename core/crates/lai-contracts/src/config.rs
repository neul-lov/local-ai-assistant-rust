//! Typed configuration sections.
//!
//! The loading mechanism (defaults < TOML file < environment < explicit overrides) lives in the
//! infrastructure crate; these are the validated shapes. Like Python's `ConfigModel` they reject
//! unknown keys; field constraints are checked by `validate`, which reports every problem the way
//! Pydantic did (`loc`, `msg`, `type`).

use serde::{Deserialize, Serialize};

use crate::ipc::MAX_TIMEOUT_MS;

pub const APP_DIR_NAME: &str = "LocalAIAssistant";
/// Usable bytes of `sockaddr_un.sun_path` on Darwin (104 including the NUL).
pub const MAX_UNIX_SOCKET_PATH_BYTES: usize = 103;
pub const GIB: i64 = 1024 * 1024 * 1024;
/// Strict cap for all model memory: 15 GB (decimal, 15 × 10^9 bytes).
pub const MODEL_MEMORY_HARD_CAP_BYTES: i64 = 15_000_000_000;

/// One validation problem (Pydantic error: dotted location, message, error type).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigIssue {
    pub loc: String,
    pub msg: String,
    #[serde(rename = "type")]
    pub kind: String,
}

/// Collects [`ConfigIssue`]s for one section.
#[derive(Debug, Default)]
pub struct Issues {
    prefix: String,
    pub items: Vec<ConfigIssue>,
}

impl Issues {
    pub fn new(prefix: &str) -> Self {
        Self {
            prefix: prefix.to_string(),
            items: Vec::new(),
        }
    }

    fn loc(&self, field: &str) -> String {
        match (self.prefix.is_empty(), field.is_empty()) {
            (true, _) => field.to_string(),
            (false, true) => self.prefix.clone(),
            (false, false) => format!("{}.{field}", self.prefix),
        }
    }

    pub fn push(&mut self, field: &str, msg: impl Into<String>, kind: &str) {
        let loc = self.loc(field);
        self.items.push(ConfigIssue {
            loc,
            msg: msg.into(),
            kind: kind.to_string(),
        });
    }

    fn int(&mut self, field: &str, value: i64, ge: Option<i64>, le: Option<i64>) {
        if let Some(ge) = ge {
            if value < ge {
                return self.push(
                    field,
                    format!("Input should be greater than or equal to {ge}"),
                    "greater_than_equal",
                );
            }
        }
        if let Some(le) = le {
            if value > le {
                self.push(
                    field,
                    format!("Input should be less than or equal to {le}"),
                    "less_than_equal",
                );
            }
        }
    }

    fn float(&mut self, field: &str, value: f64, ge: f64, le: f64) {
        if !(value <= le) {
            return self.push(
                field,
                format!("Input should be less than or equal to {le}"),
                "less_than_equal",
            );
        }
        if !(value >= ge) {
            self.push(
                field,
                format!("Input should be greater than or equal to {ge}"),
                "greater_than_equal",
            );
        }
    }

    fn pattern(&mut self, field: &str, pattern: &str, matches: bool) {
        if !matches {
            self.push(
                field,
                format!("String should match pattern '{pattern}'"),
                "string_pattern_mismatch",
            );
        }
    }
}

fn safe_name(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

// --------------------------------------------------------------------------- ipc

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct IPCConfig {
    /// `^[A-Za-z0-9_.-]+\.sock$`
    pub socket_name: String,
    /// `^[A-Za-z0-9_.-]+$`
    pub token_name: String,
    pub max_frame_bytes: i64,
    pub default_timeout_ms: i64,
    pub max_timeout_ms: i64,
    pub handshake_timeout_ms: i64,
    pub drain_timeout_ms: i64,
    pub max_connections: i64,
    pub max_inflight_per_connection: i64,
}

impl Default for IPCConfig {
    fn default() -> Self {
        Self {
            socket_name: "core.sock".into(),
            token_name: "core.token".into(),
            max_frame_bytes: 1024 * 1024,
            default_timeout_ms: 30_000,
            max_timeout_ms: 600_000,
            handshake_timeout_ms: 5_000,
            drain_timeout_ms: 5_000,
            max_connections: 8,
            max_inflight_per_connection: 32,
        }
    }
}

impl IPCConfig {
    pub fn validate(&self, issues: &mut Issues) {
        let socket_ok = self
            .socket_name
            .strip_suffix(".sock")
            .is_some_and(safe_name);
        issues.pattern("socket_name", r"^[A-Za-z0-9_.-]+\.sock$", socket_ok);
        issues.pattern(
            "token_name",
            r"^[A-Za-z0-9_.-]+$",
            safe_name(&self.token_name),
        );
        issues.int(
            "max_frame_bytes",
            self.max_frame_bytes,
            Some(4096),
            Some(16 * 1024 * 1024),
        );
        issues.int(
            "default_timeout_ms",
            self.default_timeout_ms,
            Some(1),
            Some(MAX_TIMEOUT_MS),
        );
        issues.int(
            "max_timeout_ms",
            self.max_timeout_ms,
            Some(1),
            Some(MAX_TIMEOUT_MS),
        );
        issues.int(
            "handshake_timeout_ms",
            self.handshake_timeout_ms,
            Some(50),
            Some(60_000),
        );
        issues.int(
            "drain_timeout_ms",
            self.drain_timeout_ms,
            Some(0),
            Some(120_000),
        );
        issues.int("max_connections", self.max_connections, Some(1), Some(256));
        issues.int(
            "max_inflight_per_connection",
            self.max_inflight_per_connection,
            Some(1),
            Some(1024),
        );
        if issues.items.is_empty() && self.default_timeout_ms > self.max_timeout_ms {
            issues.push(
                "",
                "Value error, default_timeout_ms must be <= max_timeout_ms",
                "value_error",
            );
        }
    }
}

// --------------------------------------------------------------------------- database

crate::str_enum! {
    pub enum SynchronousMode {
        Normal = "NORMAL",
        Full = "FULL",
    }
}

crate::str_enum! {
    pub enum IntegrityCheckMode {
        Quick = "quick",
        Full = "full",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DatabaseConfig {
    /// `^[A-Za-z0-9_.-]+$`
    pub filename: String,
    pub busy_timeout_ms: i64,
    /// FULL: the DB is the single source of truth (audit log, settings, memory) and write volume is
    /// low, so we pay an fsync per commit to keep committed transactions durable across power loss.
    /// NORMAL is allowed for throughput.
    pub synchronous: SynchronousMode,
    pub startup_integrity_check: IntegrityCheckMode,
    pub backup_keep: i64,
    pub backup_on_shutdown: bool,
    pub backup_before_migration: bool,
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            filename: "lai.sqlite3".into(),
            busy_timeout_ms: 5_000,
            synchronous: SynchronousMode::Full,
            startup_integrity_check: IntegrityCheckMode::Quick,
            backup_keep: 5,
            backup_on_shutdown: true,
            backup_before_migration: true,
        }
    }
}

impl DatabaseConfig {
    pub fn validate(&self, issues: &mut Issues) {
        issues.pattern("filename", r"^[A-Za-z0-9_.-]+$", safe_name(&self.filename));
        issues.int(
            "busy_timeout_ms",
            self.busy_timeout_ms,
            Some(0),
            Some(60_000),
        );
        issues.int("backup_keep", self.backup_keep, Some(1), Some(100));
    }
}

// --------------------------------------------------------------------------- logging

crate::str_enum! {
    pub enum LogLevel {
        Debug = "DEBUG",
        Info = "INFO",
        Warning = "WARNING",
        Error = "ERROR",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LoggingConfig {
    pub level: LogLevel,
    pub stderr: bool,
    pub file: bool,
    pub file_max_bytes: i64,
    pub file_backup_count: i64,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: LogLevel::Info,
            stderr: true,
            file: true,
            file_max_bytes: 5 * 1024 * 1024,
            file_backup_count: 5,
        }
    }
}

impl LoggingConfig {
    pub fn validate(&self, issues: &mut Issues) {
        issues.int("file_max_bytes", self.file_max_bytes, Some(64 * 1024), None);
        issues.int(
            "file_backup_count",
            self.file_backup_count,
            Some(0),
            Some(50),
        );
    }
}

// --------------------------------------------------------------------------- resources

/// Model-memory budget enforced by the Resource Governor (may be lowered, never above 15 GB).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ResourceBudgetConfig {
    pub model_memory_budget_bytes: i64,
}

impl Default for ResourceBudgetConfig {
    fn default() -> Self {
        Self {
            model_memory_budget_bytes: MODEL_MEMORY_HARD_CAP_BYTES,
        }
    }
}

impl ResourceBudgetConfig {
    pub fn validate(&self, issues: &mut Issues) {
        issues.int(
            "model_memory_budget_bytes",
            self.model_memory_budget_bytes,
            Some(256 * 1024 * 1024),
            Some(MODEL_MEMORY_HARD_CAP_BYTES),
        );
    }
}

// --------------------------------------------------------------------------- models

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelsConfig {
    /// Extra directories scanned for GGUF files and MLX model directories (besides <base>/models).
    pub search_paths: Vec<String>,
    /// Fixed engine runtime overhead added to every estimate (allocator, Metal library, Python).
    pub engine_overhead_bytes: i64,
    /// Additional overhead as a fraction of the weights (graph buffers, fragmentation).
    pub overhead_fraction: f64,
    /// Prompt-processing batch used to size logits/activation buffers.
    pub batch_tokens: i64,
    /// Generations executed at once by the engine (engines are serial; queued ones use no memory).
    pub parallel_generations: i64,
    pub max_queued_generations: i64,
    pub memory_sample_interval_ms: i64,
    pub load_timeout_seconds: f64,
    pub shutdown_timeout_seconds: f64,
    pub auto_restart_on_crash: bool,
    pub max_crash_restarts: i64,
}

impl Default for ModelsConfig {
    fn default() -> Self {
        Self {
            search_paths: Vec::new(),
            engine_overhead_bytes: 600 * 1024 * 1024,
            overhead_fraction: 0.04,
            batch_tokens: 512,
            parallel_generations: 1,
            max_queued_generations: 8,
            memory_sample_interval_ms: 500,
            load_timeout_seconds: 600.0,
            shutdown_timeout_seconds: 10.0,
            auto_restart_on_crash: true,
            max_crash_restarts: 2,
        }
    }
}

impl ModelsConfig {
    pub fn validate(&self, issues: &mut Issues) {
        if self.search_paths.len() > 32 {
            issues.push(
                "search_paths",
                format!(
                    "List should have at most 32 items after validation, not {}",
                    self.search_paths.len()
                ),
                "too_long",
            );
        }
        issues.int(
            "engine_overhead_bytes",
            self.engine_overhead_bytes,
            Some(0),
            Some(4 * GIB),
        );
        issues.float("overhead_fraction", self.overhead_fraction, 0.0, 0.5);
        issues.int("batch_tokens", self.batch_tokens, Some(32), Some(8192));
        issues.int(
            "parallel_generations",
            self.parallel_generations,
            Some(1),
            Some(1),
        );
        issues.int(
            "max_queued_generations",
            self.max_queued_generations,
            Some(0),
            Some(64),
        );
        issues.int(
            "memory_sample_interval_ms",
            self.memory_sample_interval_ms,
            Some(50),
            Some(10_000),
        );
        issues.float(
            "load_timeout_seconds",
            self.load_timeout_seconds,
            1.0,
            3600.0,
        );
        issues.float(
            "shutdown_timeout_seconds",
            self.shutdown_timeout_seconds,
            0.5,
            120.0,
        );
        issues.int(
            "max_crash_restarts",
            self.max_crash_restarts,
            Some(0),
            Some(10),
        );
    }
}

// --------------------------------------------------------------------------- automation (Phase 7)

/// Computer Control: the user-activity gate (config file / environment only).
///
/// Every allowlisted automation action first waits until the user has been idle for
/// `user_pause_seconds`. If they stay active for `max_wait_for_idle_seconds`, the action fails
/// with `USER_ACTIVE` and automation stays paused for them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AutomationConfig {
    pub user_pause_seconds: f64,
    pub max_wait_for_idle_seconds: f64,
    /// How often `activity.idle_seconds` is checked while waiting for the user to stop.
    pub idle_poll_millis: i64,
}

impl Default for AutomationConfig {
    fn default() -> Self {
        Self {
            user_pause_seconds: 2.0,
            max_wait_for_idle_seconds: 20.0,
            idle_poll_millis: 250,
        }
    }
}

impl AutomationConfig {
    pub fn validate(&self, issues: &mut Issues) {
        issues.float("user_pause_seconds", self.user_pause_seconds, 0.0, 60.0);
        issues.float(
            "max_wait_for_idle_seconds",
            self.max_wait_for_idle_seconds,
            0.0,
            600.0,
        );
        issues.int(
            "idle_poll_millis",
            self.idle_poll_millis,
            Some(10),
            Some(5000),
        );
    }
}

// --------------------------------------------------------------------------- governor (Phase 8)

crate::str_enum! {
    /// Where the system Resource Governor reads pressure from.
    pub enum GovernorSourceKind {
        /// `LAINativeHelper`'s `system.pressure` (production).
        Native = "native",
        /// A recorded trace of samples (`recorded_trace`, one JSON sample per line), replayed in
        /// order with the last one repeating: simulated load for tests and diagnostics.
        Recorded = "recorded",
        /// Nothing is sampled; the level stays NOMINAL.
        Disabled = "none",
    }
}

/// The system Resource Governor (config file / environment only; the on/off switch is the
/// `resources.adaptive_throttling` setting).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GovernorConfig {
    pub source: GovernorSourceKind,
    pub sample_interval_ms: i64,
    pub recorded_trace: Option<String>,
}

impl Default for GovernorConfig {
    fn default() -> Self {
        Self {
            source: GovernorSourceKind::Native,
            sample_interval_ms: 5_000,
            recorded_trace: None,
        }
    }
}

impl GovernorConfig {
    pub fn validate(&self, issues: &mut Issues) {
        issues.int(
            "sample_interval_ms",
            self.sample_interval_ms,
            Some(20),
            Some(600_000),
        );
        if self.source == GovernorSourceKind::Recorded
            && self.recorded_trace.as_deref().is_none_or(str::is_empty)
        {
            issues.push(
                "recorded_trace",
                "Value error, a recorded source needs recorded_trace",
                "value_error",
            );
        }
    }
}

// --------------------------------------------------------------------------- memory

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MemoryConfig {
    pub context_token_budget: i64,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            context_token_budget: 100_000,
        }
    }
}

impl MemoryConfig {
    pub fn validate(&self, issues: &mut Issues) {
        issues.int(
            "context_token_budget",
            self.context_token_budget,
            Some(1_000),
            Some(1_000_000),
        );
    }
}

// --------------------------------------------------------------------------- browser

/// Local-only browser settings (config file / environment; never changeable over IPC).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BrowserConfig {
    /// Turn the browser off entirely (the `browser.enabled` setting cannot turn it back on).
    pub enabled: bool,
    /// Chromium or headless-shell executable. Empty: a cached headless shell, then Chromium.app or
    /// Google Chrome.app. Nothing is ever downloaded.
    pub chromium_path: Option<String>,
    /// Largest file `browser_upload` may send, from `<base>/data/uploads` only.
    pub max_upload_bytes: i64,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            chromium_path: None,
            max_upload_bytes: 50 * 1024 * 1024,
        }
    }
}

impl BrowserConfig {
    pub fn validate(&self, issues: &mut Issues) {
        if let Some(path) = &self.chromium_path {
            let n = path.chars().count();
            if n > 4096 {
                issues.push(
                    "chromium_path",
                    "String should have at most 4096 characters",
                    "string_too_long",
                );
            }
        }
        issues.int(
            "max_upload_bytes",
            self.max_upload_bytes,
            Some(1),
            Some(1024 * 1024 * 1024),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid() {
        let mut issues = Issues::new("ipc");
        IPCConfig::default().validate(&mut issues);
        DatabaseConfig::default().validate(&mut issues);
        LoggingConfig::default().validate(&mut issues);
        ResourceBudgetConfig::default().validate(&mut issues);
        ModelsConfig::default().validate(&mut issues);
        MemoryConfig::default().validate(&mut issues);
        BrowserConfig::default().validate(&mut issues);
        AutomationConfig::default().validate(&mut issues);
        GovernorConfig::default().validate(&mut issues);
        assert!(issues.items.is_empty(), "{:?}", issues.items);
    }

    #[test]
    fn ipc_rules() {
        let cfg: IPCConfig =
            serde_json::from_str(r#"{"default_timeout_ms": 700000, "socket_name": "x"}"#).unwrap();
        let mut issues = Issues::new("ipc");
        cfg.validate(&mut issues);
        let locs: Vec<&str> = issues.items.iter().map(|i| i.loc.as_str()).collect();
        assert_eq!(locs, ["ipc.socket_name", "ipc.default_timeout_ms"]);

        let cfg = IPCConfig {
            default_timeout_ms: 20,
            max_timeout_ms: 10,
            ..IPCConfig::default()
        };
        let mut issues = Issues::new("ipc");
        cfg.validate(&mut issues);
        assert_eq!(
            issues.items[0].msg,
            "Value error, default_timeout_ms must be <= max_timeout_ms"
        );
        assert_eq!(issues.items[0].loc, "ipc");
        assert!(serde_json::from_str::<IPCConfig>(r#"{"bogus": 1}"#).is_err());
    }
}

/// Account Hub (Phase 6): the OAuth client and the Google endpoints (config file / environment
/// only; never changeable over IPC). Endpoints must be `https://`, or `http://127.0.0.1` (tests).
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AccountsConfig {
    /// OAuth client id of a Google Cloud "Desktop app" client. Without it, linking is disabled.
    pub google_client_id: Option<String>,
    /// The client secret Google issues to desktop clients (not confidential for installed apps,
    /// but never printed: `check-config` shows `***`).
    #[serde(serialize_with = "redact_opt")]
    pub google_client_secret: Option<String>,
    pub google_auth_endpoint: String,
    pub google_token_endpoint: String,
    pub google_revoke_endpoint: String,
    pub google_userinfo_endpoint: String,
    pub gmail_api_base: String,
    pub calendar_api_base: String,
}

/// `Debug` redacts `google_client_secret` just like `Serialize` does, so a log or panic message
/// that formats the config never shows it.
impl std::fmt::Debug for AccountsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let secret = match &self.google_client_secret {
            Some(_) => "Some(\"***\")",
            None => "None",
        };
        f.debug_struct("AccountsConfig")
            .field("google_client_id", &self.google_client_id)
            .field("google_client_secret", &format_args!("{secret}"))
            .field("google_auth_endpoint", &self.google_auth_endpoint)
            .field("google_token_endpoint", &self.google_token_endpoint)
            .field("google_revoke_endpoint", &self.google_revoke_endpoint)
            .field("google_userinfo_endpoint", &self.google_userinfo_endpoint)
            .field("gmail_api_base", &self.gmail_api_base)
            .field("calendar_api_base", &self.calendar_api_base)
            .finish()
    }
}

fn redact_opt<S: serde::Serializer>(value: &Option<String>, s: S) -> Result<S::Ok, S::Error> {
    match value {
        Some(_) => s.serialize_some("***"),
        None => s.serialize_none(),
    }
}

impl Default for AccountsConfig {
    fn default() -> Self {
        Self {
            google_client_id: None,
            google_client_secret: None,
            google_auth_endpoint: "https://accounts.google.com/o/oauth2/v2/auth".into(),
            google_token_endpoint: "https://oauth2.googleapis.com/token".into(),
            google_revoke_endpoint: "https://oauth2.googleapis.com/revoke".into(),
            google_userinfo_endpoint: "https://openidconnect.googleapis.com/v1/userinfo".into(),
            gmail_api_base: "https://gmail.googleapis.com".into(),
            calendar_api_base: "https://www.googleapis.com".into(),
        }
    }
}

impl AccountsConfig {
    pub fn validate(&self, issues: &mut Issues) {
        for (field, value) in [
            ("google_auth_endpoint", &self.google_auth_endpoint),
            ("google_token_endpoint", &self.google_token_endpoint),
            ("google_revoke_endpoint", &self.google_revoke_endpoint),
            ("google_userinfo_endpoint", &self.google_userinfo_endpoint),
            ("gmail_api_base", &self.gmail_api_base),
            ("calendar_api_base", &self.calendar_api_base),
        ] {
            if !(value.starts_with("https://") || value.starts_with("http://127.0.0.1:")) {
                issues.push(
                    field,
                    "Value error, must be an https:// URL (or http://127.0.0.1:<port> for tests)",
                    "value_error",
                );
            }
        }
        if let Some(id) = &self.google_client_id {
            if id.is_empty() || id.len() > 256 || id.chars().any(char::is_whitespace) {
                issues.push(
                    "google_client_id",
                    "Value error, not a client id",
                    "value_error",
                );
            }
        }
    }
}

#[cfg(test)]
mod accounts_config_tests {
    use super::*;

    #[test]
    fn debug_and_serialize_hide_the_client_secret() {
        let config = AccountsConfig {
            google_client_id: Some("id.apps.googleusercontent.com".into()),
            google_client_secret: Some("GOCSPX-super-secret".into()),
            ..AccountsConfig::default()
        };
        let debug = format!("{config:?}");
        assert!(!debug.contains("GOCSPX-super-secret"), "{debug}");
        assert!(debug.contains("***"), "{debug}");
        let json = serde_json::to_string(&config).unwrap();
        assert!(!json.contains("GOCSPX-super-secret"), "{json}");
        assert!(json.contains("***"));
        let none = AccountsConfig::default();
        assert!(format!("{none:?}").contains("google_client_secret: None"));
    }
}
