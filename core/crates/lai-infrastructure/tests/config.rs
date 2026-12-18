//! Configuration precedence (defaults < TOML file < env < overrides) and validation.
//! Port of `tests/unit/test_config.py`. Environment variables are passed explicitly so tests
//! never race on the process environment.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use lai_contracts::config::{LogLevel, SynchronousMode};
use lai_contracts::errors::{ErrorCode, LaiError};
use lai_infrastructure::config::{
    default_base_dir, load_settings_with_env, AppSettings, CONFIG_FILE_ENV,
};
use serde_json::{json, Value};

fn short_tmp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("lai-")
        .tempdir_in("/tmp")
        .unwrap()
}

fn write_toml(path: PathBuf, text: &str) -> PathBuf {
    std::fs::write(&path, text).unwrap();
    path
}

fn no_env() -> BTreeMap<String, String> {
    BTreeMap::new()
}

fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn load(
    file: Option<&Path>,
    overrides: Value,
    env: &BTreeMap<String, String>,
) -> Result<AppSettings, LaiError> {
    load_settings_with_env(file, overrides, env)
}

fn errors_text(err: &LaiError) -> String {
    serde_json::to_string(&err.details["errors"]).unwrap()
}

#[test]
fn defaults() {
    let tmp = short_tmp();
    let s = load(None, json!({"base_dir": tmp.path()}), &no_env()).unwrap();
    assert_eq!(s.ipc.max_frame_bytes, 1024 * 1024);
    assert_eq!(s.ipc.default_timeout_ms, 30_000);
    assert_eq!(s.database.synchronous, SynchronousMode::Full);
    assert_eq!(s.resources.model_memory_budget_bytes, 15_000_000_000);
    assert_eq!(s.memory.context_token_budget, 100_000);
    assert_eq!(s.socket_path(), tmp.path().join("run").join("core.sock"));
    assert_eq!(
        s.database_path(),
        tmp.path().join("data").join("lai.sqlite3")
    );
}

#[test]
fn default_base_dir_is_application_support() {
    let s = load(None, Value::Null, &no_env()).unwrap();
    assert_eq!(s.base_dir, default_base_dir());
    assert!(s
        .base_dir
        .ends_with("Library/Application Support/LocalAIAssistant"));
}

#[test]
fn file_overrides_defaults() {
    let tmp = short_tmp();
    let cfg = write_toml(
        tmp.path().join("c.toml"),
        &format!(
            "base_dir = \"{}\"\n[ipc]\ndefault_timeout_ms = 1234\n[database]\nsynchronous = \"NORMAL\"\n",
            tmp.path().display()
        ),
    );
    let s = load(Some(&cfg), Value::Null, &no_env()).unwrap();
    assert_eq!(s.ipc.default_timeout_ms, 1234);
    assert_eq!(s.database.synchronous, SynchronousMode::Normal);
    assert_eq!(s.ipc.max_frame_bytes, 1024 * 1024);
}

#[test]
fn env_overrides_file() {
    let tmp = short_tmp();
    let cfg = write_toml(
        tmp.path().join("c.toml"),
        &format!(
            "base_dir = \"{}\"\n[ipc]\ndefault_timeout_ms = 1234\n",
            tmp.path().display()
        ),
    );
    let e = env(&[
        ("LAI_IPC__DEFAULT_TIMEOUT_MS", "4321"),
        ("LAI_LOGGING__LEVEL", "DEBUG"),
    ]);
    let s = load(Some(&cfg), Value::Null, &e).unwrap();
    assert_eq!(s.ipc.default_timeout_ms, 4321);
    assert_eq!(s.logging.level, LogLevel::Debug);
}

#[test]
fn env_lax_coercion_and_case_insensitivity() {
    let tmp = short_tmp();
    let e = env(&[
        ("lai_database__backup_on_shutdown", "no"),
        ("LAI_MODELS__OVERHEAD_FRACTION", "0.25"),
        ("LAI_MODELS__SEARCH_PATHS", "[\"/a\", \"/b\"]"),
        ("LAI_MEMORY", "{\"context_token_budget\": 2000}"),
        ("LAI_UNRELATED", "ignored"),
    ]);
    let s = load(None, json!({"base_dir": tmp.path()}), &e).unwrap();
    assert!(!s.database.backup_on_shutdown);
    assert_eq!(s.models.overhead_fraction, 0.25);
    assert_eq!(s.models.search_paths, ["/a", "/b"]);
    assert_eq!(s.memory.context_token_budget, 2000);
}

#[test]
fn explicit_override_beats_env() {
    let tmp = short_tmp();
    let e = env(&[("LAI_BASE_DIR", "/tmp/from-env")]);
    let s = load(None, json!({"base_dir": tmp.path()}), &e).unwrap();
    assert_eq!(s.base_dir, tmp.path());
    let s = load(None, Value::Null, &e).unwrap();
    assert_eq!(s.base_dir, Path::new("/tmp/from-env"));
}

#[test]
fn config_file_from_env_var() {
    let tmp = short_tmp();
    let cfg = write_toml(
        tmp.path().join("c.toml"),
        &format!(
            "base_dir = \"{}\"\n[ipc]\nmax_connections = 3\n",
            tmp.path().display()
        ),
    );
    let e = env(&[(CONFIG_FILE_ENV, cfg.to_str().unwrap())]);
    assert_eq!(load(None, Value::Null, &e).unwrap().ipc.max_connections, 3);
    let missing = env(&[(CONFIG_FILE_ENV, "/tmp/definitely-missing-lai.toml")]);
    let err = load(None, Value::Null, &missing).unwrap_err();
    assert_eq!(err.message, "config file from $LAI_CONFIG_FILE not found");
}

#[test]
fn invalid_value_in_file() {
    let tmp = short_tmp();
    let cfg = write_toml(tmp.path().join("c.toml"), "[ipc]\nmax_frame_bytes = 10\n");
    let err = load(Some(&cfg), json!({"base_dir": tmp.path()}), &no_env()).unwrap_err();
    assert_eq!(err.code, ErrorCode::ConfigInvalid);
    assert_eq!(err.message, "invalid configuration");
    let errors = err.details["errors"].as_array().unwrap();
    assert!(!errors.is_empty());
    assert!(errors_text(&err).contains("ipc.max_frame_bytes"));
    assert_eq!(err.details["config_file"], json!(cfg.display().to_string()));
}

#[test]
fn unknown_key_rejected() {
    let tmp = short_tmp();
    let cfg = write_toml(tmp.path().join("c.toml"), "[ipc]\nlisten_tcp_port = 8080\n");
    let err = load(Some(&cfg), json!({"base_dir": tmp.path()}), &no_env()).unwrap_err();
    assert_eq!(err.code, ErrorCode::ConfigInvalid);
    assert_eq!(
        err.details["errors"][0],
        json!({"loc": "ipc.listen_tcp_port", "msg": "Extra inputs are not permitted", "type": "extra_forbidden"})
    );
    let err = load(None, json!({"base_dir": tmp.path(), "bogus": 1}), &no_env()).unwrap_err();
    assert!(errors_text(&err).contains("bogus"));
}

#[test]
fn invalid_env_value() {
    let tmp = short_tmp();
    let e = env(&[("LAI_IPC__MAX_CONNECTIONS", "lots")]);
    let err = load(None, json!({"base_dir": tmp.path()}), &e).unwrap_err();
    assert_eq!(err.code, ErrorCode::ConfigInvalid);
    assert_eq!(err.details["errors"][0]["type"], "int_parsing");
}

#[test]
fn cross_field_validation() {
    let tmp = short_tmp();
    let err = load(
        None,
        json!({"base_dir": tmp.path(), "ipc": {"default_timeout_ms": 5000, "max_timeout_ms": 1000}}),
        &no_env(),
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::ConfigInvalid);
    assert!(errors_text(&err).contains("default_timeout_ms must be <= max_timeout_ms"));
}

#[test]
fn invalid_toml() {
    let tmp = short_tmp();
    let cfg = write_toml(tmp.path().join("c.toml"), "this is = = not toml");
    let err = load(Some(&cfg), json!({"base_dir": tmp.path()}), &no_env()).unwrap_err();
    assert_eq!(err.code, ErrorCode::ConfigInvalid);
    assert!(err.message.contains("TOML"));
}

#[test]
fn missing_explicit_file() {
    let tmp = short_tmp();
    let err = load(
        Some(&tmp.path().join("missing.toml")),
        Value::Null,
        &no_env(),
    )
    .unwrap_err();
    assert!(err.message.contains("not found"));
}

#[test]
fn relative_base_dir_rejected() {
    let err = load(None, json!({"base_dir": "relative/dir"}), &no_env()).unwrap_err();
    assert_eq!(err.code, ErrorCode::ConfigInvalid);
    assert!(errors_text(&err).contains("base_dir must be an absolute path"));
}

#[test]
fn socket_path_length_limit() {
    let base = format!("/tmp/{}", "x".repeat(120));
    let err = load(None, json!({"base_dir": base}), &no_env()).unwrap_err();
    assert!(errors_text(&err).contains("socket path"));
}

#[test]
fn tilde_is_expanded() {
    let s = load(None, json!({"base_dir": "~/lai-test-dir"}), &no_env()).unwrap();
    assert!(s.base_dir.is_absolute());
    assert!(s.base_dir.ends_with("lai-test-dir"));
}

// `test_settings_are_immutable` has no Rust counterpart: `AppSettings` values are immutable
// unless bound `mut`, which the compiler enforces.
