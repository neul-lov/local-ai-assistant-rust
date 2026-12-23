//! Centralized configuration loading.
//!
//! Precedence (lowest -> highest):
//!
//! 1. field defaults
//! 2. TOML config file (`--config`, `$LAI_CONFIG_FILE` or `<base_dir>/config.toml`)
//! 3. environment variables (`LAI_` prefix, `__` for nesting, e.g. `LAI_IPC__MAX_FRAME_BYTES`)
//! 4. explicit overrides passed to [`load_settings`] (e.g. CLI flags)
//!
//! Sources are deep-merged as JSON, coerced leniently like Pydantic's lax mode (environment
//! strings become ints / bools / floats), then validated. Any problem raises a `ConfigError`
//! (`CONFIG_INVALID`) whose `details.errors` lists `{loc, msg, type}` like Pydantic.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use lai_contracts::base::{JsonMap, JsonValue};
use lai_contracts::config::{
    AccountsConfig, AutomationConfig, BrowserConfig, ConfigIssue, DatabaseConfig, GovernorConfig,
    IPCConfig, Issues, LoggingConfig, MemoryConfig, ModelsConfig, ResourceBudgetConfig,
    MAX_UNIX_SOCKET_PATH_BYTES,
};
use lai_contracts::errors::{LaiError, LaiResult};
use serde::{Deserialize, Serialize};

pub use lai_platform::paths::default_base_dir;

pub const CONFIG_FILE_ENV: &str = "LAI_CONFIG_FILE";
pub const CONFIG_FILE_NAME: &str = "config.toml";
pub const ENV_PREFIX: &str = "LAI_";
pub const ENV_NESTED_DELIMITER: &str = "__";

/// Validated, immutable application settings (Python `AppSettings`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppSettings {
    pub base_dir: PathBuf,
    pub ipc: IPCConfig,
    pub database: DatabaseConfig,
    pub logging: LoggingConfig,
    pub resources: ResourceBudgetConfig,
    pub memory: MemoryConfig,
    pub models: ModelsConfig,
    pub browser: BrowserConfig,
    pub accounts: AccountsConfig,
    pub automation: AutomationConfig,
    pub governor: GovernorConfig,
}

impl AppSettings {
    /// All defaults with the given base dir (not validated; prefer [`load_settings`]).
    pub fn with_base_dir(base_dir: impl Into<PathBuf>) -> Self {
        Self {
            base_dir: base_dir.into(),
            ipc: IPCConfig::default(),
            database: DatabaseConfig::default(),
            logging: LoggingConfig::default(),
            resources: ResourceBudgetConfig::default(),
            memory: MemoryConfig::default(),
            models: ModelsConfig::default(),
            browser: BrowserConfig::default(),
            accounts: AccountsConfig::default(),
            automation: AutomationConfig::default(),
            governor: GovernorConfig::default(),
        }
    }

    pub fn run_dir(&self) -> PathBuf {
        self.base_dir.join("run")
    }
    pub fn data_dir(&self) -> PathBuf {
        self.base_dir.join("data")
    }
    pub fn backup_dir(&self) -> PathBuf {
        self.base_dir.join("backups")
    }
    pub fn quarantine_dir(&self) -> PathBuf {
        self.base_dir.join("quarantine")
    }
    pub fn log_dir(&self) -> PathBuf {
        self.base_dir.join("logs")
    }
    pub fn models_dir(&self) -> PathBuf {
        self.base_dir.join("models")
    }
    /// The only folder `browser_upload` may take files from.
    pub fn uploads_dir(&self) -> PathBuf {
        self.data_dir().join("uploads")
    }
    /// Browser downloads (isolated: nothing in it is ever opened or run by the assistant).
    pub fn downloads_dir(&self) -> PathBuf {
        self.data_dir().join("downloads")
    }
    pub fn browser_log_path(&self) -> PathBuf {
        self.log_dir().join("browser.log")
    }
    pub fn screen_helper_log_path(&self) -> PathBuf {
        self.log_dir().join("screen-helper.log")
    }
    pub fn engine_log_path(&self) -> PathBuf {
        self.log_dir().join("engine.log")
    }
    pub fn socket_path(&self) -> PathBuf {
        self.run_dir().join(&self.ipc.socket_name)
    }
    pub fn token_path(&self) -> PathBuf {
        self.run_dir().join(&self.ipc.token_name)
    }
    pub fn lock_path(&self) -> PathBuf {
        self.run_dir().join("core.lock")
    }
    pub fn database_path(&self) -> PathBuf {
        self.data_dir().join(&self.database.filename)
    }
}

// --------------------------------------------------------------------------- file resolution

fn expand_user(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if text == "~" {
        return lai_platform::paths::home_dir();
    }
    match text.strip_prefix("~/") {
        Some(rest) => lai_platform::paths::home_dir().join(rest),
        None => path.to_path_buf(),
    }
}

/// Pick the config file: explicit arg > `$LAI_CONFIG_FILE` > default location (if present).
pub fn resolve_config_file(
    explicit: Option<&Path>,
    env: &BTreeMap<String, String>,
) -> LaiResult<Option<PathBuf>> {
    if let Some(explicit) = explicit {
        let path = expand_user(explicit);
        if !path.is_file() {
            return Err(LaiError::config("config file not found")
                .detail("path", path.display().to_string()));
        }
        return Ok(Some(path));
    }
    if let Some(value) = env.get(CONFIG_FILE_ENV).filter(|v| !v.is_empty()) {
        let path = expand_user(Path::new(value));
        if !path.is_file() {
            return Err(
                LaiError::config(format!("config file from ${CONFIG_FILE_ENV} not found"))
                    .detail("path", path.display().to_string()),
            );
        }
        return Ok(Some(path));
    }
    let default = default_base_dir().join(CONFIG_FILE_NAME);
    Ok(default.is_file().then_some(default))
}

// --------------------------------------------------------------------------- sources

fn toml_to_json(value: toml::Value) -> JsonValue {
    match value {
        toml::Value::String(s) => JsonValue::String(s),
        toml::Value::Integer(i) => i.into(),
        toml::Value::Float(f) => serde_json::Number::from_f64(f)
            .map(JsonValue::Number)
            .unwrap_or(JsonValue::Null),
        toml::Value::Boolean(b) => b.into(),
        toml::Value::Datetime(d) => JsonValue::String(d.to_string()),
        toml::Value::Array(items) => {
            JsonValue::Array(items.into_iter().map(toml_to_json).collect())
        }
        toml::Value::Table(table) => JsonValue::Object(
            table
                .into_iter()
                .map(|(k, v)| (k, toml_to_json(v)))
                .collect(),
        ),
    }
}

fn read_toml(path: &Path) -> LaiResult<JsonMap> {
    let text = std::fs::read(path).map_err(|e| {
        LaiError::config("config file could not be read")
            .detail("path", path.display().to_string())
            .detail("error", e.to_string())
    })?;
    let invalid = |error: String| {
        LaiError::config("config file is not valid TOML")
            .detail("path", path.display().to_string())
            .detail("error", error)
    };
    let text = String::from_utf8(text).map_err(|e| invalid(e.to_string()))?;
    let table: toml::Table = text
        .parse()
        .map_err(|e: toml::de::Error| invalid(e.to_string()))?;
    match toml_to_json(toml::Value::Table(table)) {
        JsonValue::Object(map) => Ok(map),
        _ => unreachable!("a TOML table converts to an object"),
    }
}

const FIELDS: &[&str] = &[
    "base_dir",
    "ipc",
    "database",
    "logging",
    "resources",
    "memory",
    "models",
    "browser",
    "accounts",
    "automation",
    "governor",
];

/// `LAI_*` variables as a nested JSON object (pydantic-settings `EnvSettingsSource`): matching is
/// case-insensitive, `__` nests, and a whole section may be given as a JSON object
/// (`LAI_IPC='{"max_connections": 3}'`). Unrelated `LAI_*` variables are ignored.
fn env_source(env: &BTreeMap<String, String>) -> LaiResult<JsonMap> {
    let mut out = JsonMap::new();
    for (key, value) in env {
        let lower = key.to_lowercase();
        let Some(rest) = lower.strip_prefix(&ENV_PREFIX.to_lowercase()) else {
            continue;
        };
        let mut parts = rest.split(ENV_NESTED_DELIMITER);
        let field = parts.next().unwrap_or_default();
        if !FIELDS.contains(&field) {
            continue;
        }
        let path: Vec<&str> = parts.collect();
        if path.is_empty() {
            let parsed = if field == "base_dir" {
                JsonValue::String(value.clone())
            } else {
                serde_json::from_str::<JsonValue>(value).map_err(|_| {
                    LaiError::config(format!(
                        "error parsing value for field \"{field}\" from source \"EnvSettingsSource\""
                    ))
                })?
            };
            deep_update(&mut out, field, parsed);
            continue;
        }
        if path.iter().any(|p| p.is_empty()) {
            continue;
        }
        let mut nested = JsonValue::String(value.clone());
        for part in path.iter().rev() {
            let mut map = JsonMap::new();
            map.insert((*part).to_string(), nested);
            nested = JsonValue::Object(map);
        }
        deep_update(&mut out, field, nested);
    }
    Ok(out)
}

/// Merge `value` into `target[key]`, recursing into objects (pydantic `deep_update`).
fn deep_update(target: &mut JsonMap, key: &str, value: JsonValue) {
    match (target.get_mut(key), value) {
        (Some(JsonValue::Object(existing)), JsonValue::Object(incoming)) => {
            for (k, v) in incoming {
                deep_update(existing, &k, v);
            }
        }
        (_, value) => {
            target.insert(key.to_string(), value);
        }
    }
}

fn merge(target: &mut JsonMap, source: JsonMap) {
    for (k, v) in source {
        deep_update(target, &k, v);
    }
}

// --------------------------------------------------------------------------- lax coercion

#[derive(Clone, Copy)]
enum Kind {
    Int,
    Float,
    Bool,
    Str,
    OptStr,
    StrList,
    Choice(&'static [&'static str], &'static str),
}

const SYNCHRONOUS: &[&str] = &["NORMAL", "FULL"];
const INTEGRITY: &[&str] = &["quick", "full"];
const LEVELS: &[&str] = &["DEBUG", "INFO", "WARNING", "ERROR"];

fn field_kind(section: &str, field: &str, default: &JsonValue) -> Kind {
    match (section, field) {
        ("database", "synchronous") => Kind::Choice(SYNCHRONOUS, "enum"),
        ("database", "startup_integrity_check") => Kind::Choice(INTEGRITY, "enum"),
        ("logging", "level") => Kind::Choice(LEVELS, "literal_error"),
        ("browser", "chromium_path") => Kind::OptStr,
        ("accounts", "google_client_id" | "google_client_secret") => Kind::OptStr,
        _ => match default {
            JsonValue::Bool(_) => Kind::Bool,
            JsonValue::Number(n) if n.is_f64() => Kind::Float,
            JsonValue::Number(_) => Kind::Int,
            JsonValue::Array(_) => Kind::StrList,
            _ => Kind::Str,
        },
    }
}

fn choice_message(choices: &[&str]) -> String {
    let quoted: Vec<String> = choices.iter().map(|c| format!("'{c}'")).collect();
    match quoted.split_last() {
        Some((last, rest)) if !rest.is_empty() => {
            format!("Input should be {} or {last}", rest.join(", "))
        }
        _ => format!("Input should be {}", quoted.join("")),
    }
}

type Coerced = Result<JsonValue, (String, &'static str)>;

fn coerce_int(value: &JsonValue) -> Coerced {
    match value {
        JsonValue::Number(n) if n.is_i64() || n.is_u64() => Ok(value.clone()),
        JsonValue::Number(n) => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            if f.fract() == 0.0 && f.is_finite() && f.abs() < 9.2e18 {
                Ok((f as i64).into())
            } else {
                Err((
                    "Input should be a valid integer, got a number with a fractional part".into(),
                    "int_from_float",
                ))
            }
        }
        JsonValue::String(s) => s.trim().parse::<i64>().map(Into::into).map_err(|_| {
            (
                "Input should be a valid integer, unable to parse string as an integer".into(),
                "int_parsing",
            )
        }),
        _ => Err(("Input should be a valid integer".into(), "int_type")),
    }
}

fn coerce_float(value: &JsonValue) -> Coerced {
    match value {
        JsonValue::Number(n) => Ok(n.as_f64().unwrap_or(0.0).into()),
        JsonValue::String(s) => s
            .trim()
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(JsonValue::Number)
            .ok_or((
                "Input should be a valid number, unable to parse string as a number".into(),
                "float_parsing",
            )),
        _ => Err(("Input should be a valid number".into(), "float_type")),
    }
}

fn coerce_bool(value: &JsonValue) -> Coerced {
    let parsing = || {
        (
            "Input should be a valid boolean, unable to interpret input".to_string(),
            "bool_parsing",
        )
    };
    match value {
        JsonValue::Bool(_) => Ok(value.clone()),
        JsonValue::Number(n) => match n.as_f64() {
            Some(0.0) => Ok(false.into()),
            Some(1.0) => Ok(true.into()),
            _ => Err(parsing()),
        },
        JsonValue::String(s) => match s.trim().to_lowercase().as_str() {
            "0" | "off" | "f" | "false" | "n" | "no" => Ok(false.into()),
            "1" | "on" | "t" | "true" | "y" | "yes" => Ok(true.into()),
            _ => Err(parsing()),
        },
        _ => Err(("Input should be a valid boolean".into(), "bool_type")),
    }
}

fn coerce_str(value: &JsonValue) -> Coerced {
    match value {
        JsonValue::String(_) => Ok(value.clone()),
        _ => Err(("Input should be a valid string".into(), "string_type")),
    }
}

fn coerce_field(
    kind: Kind,
    value: &JsonValue,
    loc: &str,
    issues: &mut Vec<ConfigIssue>,
) -> JsonValue {
    let result = match kind {
        Kind::Int => coerce_int(value),
        Kind::Float => coerce_float(value),
        Kind::Bool => coerce_bool(value),
        Kind::Str => coerce_str(value),
        Kind::OptStr if value.is_null() => Ok(JsonValue::Null),
        Kind::OptStr => coerce_str(value),
        Kind::Choice(choices, kind) => match value {
            JsonValue::String(s) if choices.contains(&s.as_str()) => Ok(value.clone()),
            _ => Err((choice_message(choices), kind)),
        },
        Kind::StrList => {
            let parsed = match value {
                JsonValue::String(s) => serde_json::from_str::<JsonValue>(s).ok(),
                other => Some(other.clone()),
            };
            match parsed {
                Some(JsonValue::Array(items)) => {
                    let mut out = Vec::with_capacity(items.len());
                    for (i, item) in items.iter().enumerate() {
                        match coerce_str(item) {
                            Ok(v) => out.push(v),
                            Err((msg, kind)) => issue(issues, &format!("{loc}.{i}"), msg, kind),
                        }
                    }
                    Ok(JsonValue::Array(out))
                }
                _ => Err(("Input should be a valid list".into(), "list_type")),
            }
        }
    };
    match result {
        Ok(v) => v,
        Err((msg, kind)) => {
            issue(issues, loc, msg, kind);
            value.clone()
        }
    }
}

fn issue(issues: &mut Vec<ConfigIssue>, loc: &str, msg: impl Into<String>, kind: &str) {
    issues.push(ConfigIssue {
        loc: loc.to_string(),
        msg: msg.into(),
        kind: kind.to_string(),
    });
}

fn section_class(section: &str) -> &'static str {
    match section {
        "ipc" => "IPCConfig",
        "database" => "DatabaseConfig",
        "logging" => "LoggingConfig",
        "resources" => "ResourceBudgetConfig",
        "memory" => "MemoryConfig",
        "models" => "ModelsConfig",
        "accounts" => "AccountsConfig",
        "automation" => "AutomationConfig",
        "governor" => "GovernorConfig",
        _ => "BrowserConfig",
    }
}

fn section_defaults(section: &str) -> JsonMap {
    let value = match section {
        "ipc" => serde_json::to_value(IPCConfig::default()),
        "database" => serde_json::to_value(DatabaseConfig::default()),
        "logging" => serde_json::to_value(LoggingConfig::default()),
        "resources" => serde_json::to_value(ResourceBudgetConfig::default()),
        "memory" => serde_json::to_value(MemoryConfig::default()),
        "models" => serde_json::to_value(ModelsConfig::default()),
        "accounts" => serde_json::to_value(AccountsConfig::default()),
        "automation" => serde_json::to_value(AutomationConfig::default()),
        "governor" => serde_json::to_value(GovernorConfig::default()),
        _ => serde_json::to_value(BrowserConfig::default()),
    };
    match value {
        Ok(JsonValue::Object(map)) => map,
        _ => JsonMap::new(),
    }
}

fn coerce_section(section: &str, value: &JsonValue, issues: &mut Vec<ConfigIssue>) -> JsonValue {
    let JsonValue::Object(map) = value else {
        issue(
            issues,
            section,
            format!(
                "Input should be a valid dictionary or instance of {}",
                section_class(section)
            ),
            "model_type",
        );
        return JsonValue::Object(JsonMap::new());
    };
    let defaults = section_defaults(section);
    let mut out = JsonMap::new();
    for (key, raw) in map {
        let loc = format!("{section}.{key}");
        let Some(default) = defaults.get(key) else {
            issue(
                issues,
                &loc,
                "Extra inputs are not permitted",
                "extra_forbidden",
            );
            continue;
        };
        let kind = field_kind(section, key, default);
        out.insert(key.clone(), coerce_field(kind, raw, &loc, issues));
    }
    JsonValue::Object(out)
}

fn parse_section<T: serde::de::DeserializeOwned + Default>(
    section: &str,
    value: Option<JsonValue>,
    issues: &mut Vec<ConfigIssue>,
) -> T {
    match value {
        None => T::default(),
        Some(v) => serde_json::from_value(v).unwrap_or_else(|e| {
            issue(issues, section, format!("Value error, {e}"), "value_error");
            T::default()
        }),
    }
}

/// Validate a merged source object into [`AppSettings`].
fn build_settings(mut merged: JsonMap) -> Result<AppSettings, Vec<ConfigIssue>> {
    let mut issues = Vec::new();
    let mut sections: BTreeMap<&str, JsonValue> = BTreeMap::new();
    let mut base_dir: Option<PathBuf> = None;
    for key in merged.keys().cloned().collect::<Vec<_>>() {
        if !FIELDS.contains(&key.as_str()) {
            issue(
                &mut issues,
                &key,
                "Extra inputs are not permitted",
                "extra_forbidden",
            );
        }
    }
    match merged.remove("base_dir") {
        None => {}
        Some(JsonValue::String(s)) => base_dir = Some(PathBuf::from(s)),
        Some(_) => issue(
            &mut issues,
            "base_dir",
            "Input should be a valid path",
            "path_type",
        ),
    }
    for field in &FIELDS[1..] {
        if let Some(value) = merged.remove(*field) {
            sections.insert(field, coerce_section(field, &value, &mut issues));
        }
    }

    let base_dir = match base_dir {
        None => Some(default_base_dir()),
        Some(path) => {
            let expanded = expand_user(&path);
            if expanded.is_absolute() {
                Some(expanded)
            } else {
                issue(
                    &mut issues,
                    "base_dir",
                    "Value error, base_dir must be an absolute path",
                    "value_error",
                );
                None
            }
        }
    };

    let mut take = |name: &str| sections.remove(name);
    let ipc: IPCConfig = parse_section("ipc", take("ipc"), &mut issues);
    let database: DatabaseConfig = parse_section("database", take("database"), &mut issues);
    let logging: LoggingConfig = parse_section("logging", take("logging"), &mut issues);
    let resources: ResourceBudgetConfig =
        parse_section("resources", take("resources"), &mut issues);
    let memory: MemoryConfig = parse_section("memory", take("memory"), &mut issues);
    let models: ModelsConfig = parse_section("models", take("models"), &mut issues);
    let browser: BrowserConfig = parse_section("browser", take("browser"), &mut issues);
    let accounts: AccountsConfig = parse_section("accounts", take("accounts"), &mut issues);
    let automation: AutomationConfig = parse_section("automation", take("automation"), &mut issues);
    let governor: GovernorConfig = parse_section("governor", take("governor"), &mut issues);

    // Range / pattern constraints (only meaningful for sections that parsed).
    let mut check = |name: &str, f: &dyn Fn(&mut Issues)| {
        if issues
            .iter()
            .any(|i| i.loc == name || i.loc.starts_with(&format!("{name}.")))
        {
            return;
        }
        let mut section_issues = Issues::new(name);
        f(&mut section_issues);
        issues.extend(section_issues.items);
    };
    check("ipc", &|i| ipc.validate(i));
    check("database", &|i| database.validate(i));
    check("logging", &|i| logging.validate(i));
    check("resources", &|i| resources.validate(i));
    check("memory", &|i| memory.validate(i));
    check("models", &|i| models.validate(i));
    check("browser", &|i| browser.validate(i));
    check("accounts", &|i| accounts.validate(i));
    check("automation", &|i| automation.validate(i));
    check("governor", &|i| governor.validate(i));

    if !issues.is_empty() {
        return Err(issues);
    }
    let settings = AppSettings {
        base_dir: base_dir.expect("base_dir is valid when there are no issues"),
        ipc,
        database,
        logging,
        resources,
        memory,
        models,
        browser,
        accounts,
        automation,
        governor,
    };
    let length = settings.socket_path().as_os_str().len();
    if length > MAX_UNIX_SOCKET_PATH_BYTES {
        return Err(vec![ConfigIssue {
            loc: String::new(),
            msg: format!(
                "Value error, socket path is {length} bytes; Darwin allows at most {MAX_UNIX_SOCKET_PATH_BYTES}"
            ),
            kind: "value_error".into(),
        }]);
    }
    Ok(settings)
}

// --------------------------------------------------------------------------- entry points

/// The process environment as a map (what [`load_settings`] reads).
pub fn process_env() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

/// Load settings from the process environment. `overrides` is a JSON object of explicit values
/// (Python keyword arguments), e.g. `json!({"base_dir": "/tmp/x", "ipc": {"max_connections": 2}})`;
/// `Null` means none.
pub fn load_settings(config_file: Option<&Path>, overrides: JsonValue) -> LaiResult<AppSettings> {
    load_settings_with_env(config_file, overrides, &process_env())
}

/// [`load_settings`] reading `LAI_*` variables (and `LAI_CONFIG_FILE`) from `env`.
pub fn load_settings_with_env(
    config_file: Option<&Path>,
    overrides: JsonValue,
    env: &BTreeMap<String, String>,
) -> LaiResult<AppSettings> {
    let path = resolve_config_file(config_file, env)?;
    let mut merged = JsonMap::new();
    if let Some(path) = &path {
        merge(&mut merged, read_toml(path)?);
    }
    merge(&mut merged, env_source(env)?);
    match overrides {
        JsonValue::Null => {}
        JsonValue::Object(map) => merge(&mut merged, map),
        _ => {
            return Err(LaiError::config(
                "configuration overrides must be an object",
            ))
        }
    }
    build_settings(merged).map_err(|issues| {
        let errors: Vec<JsonValue> = issues
            .iter()
            .map(|i| serde_json::to_value(i).unwrap_or(JsonValue::Null))
            .collect();
        LaiError::config("invalid configuration")
            .detail(
                "config_file",
                path.as_ref().map(|p| p.display().to_string()),
            )
            .detail("errors", errors)
    })
}
