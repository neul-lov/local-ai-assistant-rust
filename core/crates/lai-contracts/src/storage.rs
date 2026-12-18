//! Storage-facing contracts (backup, database status, settings store).

use std::path::PathBuf;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::base::{JsonMap, JsonValue, Timestamp};
use crate::errors::LaiResult;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupInfo {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub created_at: Timestamp,
}

crate::str_enum! {
    pub enum RecoveryAction {
        None = "none",
        RestoredFromBackup = "restored_from_backup",
        Reinitialized = "reinitialized",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryReport {
    pub action: RecoveryAction,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub quarantined_files: Vec<PathBuf>,
    #[serde(default)]
    pub restored_from: Option<PathBuf>,
}

impl RecoveryReport {
    pub fn none() -> Self {
        Self {
            action: RecoveryAction::None,
            reason: None,
            quarantined_files: Vec::new(),
            restored_from: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PragmaReport {
    pub journal_mode: String,
    pub foreign_keys: bool,
    pub synchronous: String,
    pub busy_timeout_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseStartupReport {
    pub path: PathBuf,
    pub sqlite_version: String,
    pub fts5_available: bool,
    pub json1_available: bool,
    pub integrity: String,
    pub pragmas: PragmaReport,
    pub recovery: RecoveryReport,
    pub applied_migrations: Vec<i64>,
    pub schema_version: i64,
    #[serde(default)]
    pub pre_migration_backup: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppliedMigration {
    pub version: i64,
    pub name: String,
    pub checksum: String,
    pub applied_at: Timestamp,
}

#[async_trait]
pub trait BackupService: Send + Sync {
    async fn create_backup(&self) -> LaiResult<BackupInfo>;
}

/// Typed key/value store for user-changeable runtime settings.
///
/// Keys are restricted to a registry; secret-like keys are always refused.
#[async_trait]
pub trait SettingsStore: Send + Sync {
    async fn get(&self, key: &str) -> LaiResult<JsonValue>;
    async fn set(&self, key: &str, value: JsonValue, actor: &str) -> LaiResult<()>;
    async fn all(&self) -> LaiResult<JsonMap>;
}
