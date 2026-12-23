//! SQLite database lifecycle component.
//!
//! All access goes through one connection guarded by a mutex and used only from blocking worker
//! threads (`spawn_blocking`), so the connection is never used concurrently and writes are
//! serialized (the Python core used a single dedicated thread).

use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use lai_contracts::config::DatabaseConfig;
use lai_contracts::lifecycle::{Component, HealthCheck};
use lai_contracts::storage::{
    BackupInfo, BackupService, DatabaseStartupReport, RecoveryAction, RecoveryReport,
};
use lai_contracts::{ErrorKind, LaiError, LaiResult};
use rusqlite::Connection;

use crate::connection::{detect_capabilities, open_connection, read_pragmas, OpenError};
use crate::maintenance::{
    backup_is_valid, create_backup, create_private_file, list_backups, quarantine_database,
    restore_backup, run_integrity_check,
};
use crate::migrations_runner::MigrationRunner;

const LOG_TARGET: &str = "lai_core.infrastructure.db.database";

/// Primary result codes meaning "the file itself is damaged / not a database".
const CORRUPTION_CODES: [i32; 2] = [11, 26]; // SQLITE_CORRUPT, SQLITE_NOTADB

/// Is `err` an SQLite error whose primary code means the file is corrupt?
pub fn is_corruption_error(err: &rusqlite::Error) -> bool {
    match err {
        rusqlite::Error::SqliteFailure(e, _) => {
            CORRUPTION_CODES.contains(&(e.extended_code.get() & 0xFF))
        }
        _ => false,
    }
}

fn is_corruption(err: &OpenError) -> bool {
    match err {
        OpenError::Sqlite(e) => is_corruption_error(e),
        OpenError::Lai(e) => e.is(ErrorKind::DatabaseCorrupt),
    }
}

struct Inner {
    path: PathBuf,
    backup_dir: PathBuf,
    quarantine_dir: PathBuf,
    config: DatabaseConfig,
    runner: MigrationRunner,
    conn: Mutex<Option<Connection>>,
    started: AtomicBool,
    report: Mutex<Option<DatabaseStartupReport>>,
    lifecycle: tokio::sync::Mutex<()>,
}

/// The SQLite database component (Python `SqliteDatabase`).
pub struct SqliteDatabase {
    inner: Arc<Inner>,
}

impl SqliteDatabase {
    pub fn new(
        path: impl Into<PathBuf>,
        backup_dir: impl Into<PathBuf>,
        quarantine_dir: impl Into<PathBuf>,
        config: DatabaseConfig,
    ) -> Self {
        Self::with_runner(
            path,
            backup_dir,
            quarantine_dir,
            config,
            MigrationRunner::bundled(),
        )
    }

    pub fn with_runner(
        path: impl Into<PathBuf>,
        backup_dir: impl Into<PathBuf>,
        quarantine_dir: impl Into<PathBuf>,
        config: DatabaseConfig,
        runner: MigrationRunner,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                path: path.into(),
                backup_dir: backup_dir.into(),
                quarantine_dir: quarantine_dir.into(),
                config,
                runner,
                conn: Mutex::new(None),
                started: AtomicBool::new(false),
                report: Mutex::new(None),
                lifecycle: tokio::sync::Mutex::new(()),
            }),
        }
    }

    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    pub fn backup_dir(&self) -> &Path {
        &self.inner.backup_dir
    }

    pub fn startup_report(&self) -> Option<DatabaseStartupReport> {
        self.inner
            .report
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn is_started(&self) -> bool {
        self.inner.started.load(Ordering::SeqCst)
    }

    // ------------------------------------------------------------------ lifecycle

    pub async fn start(&self) -> LaiResult<()> {
        let _guard = self.inner.lifecycle.lock().await;
        if self.is_started() {
            return Ok(());
        }
        for dir in [
            self.inner.path.parent().map(Path::to_path_buf),
            Some(self.inner.backup_dir.clone()),
            Some(self.inner.quarantine_dir.clone()),
        ]
        .into_iter()
        .flatten()
        {
            if !dir.as_os_str().is_empty() {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&dir)
                    .map_err(|e| {
                        LaiError::storage("could not create database directory")
                            .detail("path", dir.display().to_string())
                            .detail("error", e.to_string())
                    })?;
            }
        }
        let inner = self.inner.clone();
        let result = blocking(move || inner.open_sync()).await;
        let report = match result {
            Ok(report) => report,
            Err(err) => {
                let inner = self.inner.clone();
                let _ = blocking(move || {
                    inner.close_sync();
                    Ok(())
                })
                .await;
                return Err(err);
            }
        };
        log::info!(
            target: LOG_TARGET,
            path = report.path.display().to_string().as_str(),
            schema_version = report.schema_version,
            applied_migrations = serde_json::to_string(&report.applied_migrations).unwrap_or_default().as_str(),
            recovery = report.recovery.action.as_str();
            "database.started"
        );
        *self
            .inner
            .report
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(report);
        self.inner.started.store(true, Ordering::SeqCst);
        Ok(())
    }

    pub async fn stop(&self) -> LaiResult<()> {
        let _guard = self.inner.lifecycle.lock().await;
        if !self.is_started() {
            return Ok(());
        }
        let has_conn = self
            .inner
            .conn
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        if self.inner.config.backup_on_shutdown && has_conn {
            let inner = self.inner.clone();
            match blocking(move || inner.backup_sync()).await {
                Ok(info) => log::info!(
                    target: LOG_TARGET,
                    path = info.path.display().to_string().as_str();
                    "database.shutdown_backup"
                ),
                Err(err) => log::error!(
                    target: LOG_TARGET,
                    error = err.to_string().as_str();
                    "database.shutdown_backup_failed"
                ),
            }
        }
        let inner = self.inner.clone();
        let _ = blocking(move || {
            inner.close_sync();
            Ok(())
        })
        .await;
        self.inner.started.store(false, Ordering::SeqCst);
        Ok(())
    }

    pub async fn check_health(&self) -> HealthCheck {
        let open = self.is_started()
            && self
                .inner
                .conn
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_some();
        if !open {
            return HealthCheck::failing("not open");
        }
        if let Err(err) = self
            .run(|c| crate::sql::SqlResultExt::db(c.query_row("SELECT 1", [], |_| Ok(()))))
            .await
        {
            return HealthCheck::failing(format!("query failed: {}", err.code));
        }
        let version = self.startup_report().map_or(0, |r| r.schema_version);
        HealthCheck::ok_with(format!("schema v{version}"))
    }

    // ------------------------------------------------------------------ access

    /// Execute `f(conn)` on a blocking worker thread holding the connection.
    pub async fn run<T, F>(&self, f: F) -> LaiResult<T>
    where
        F: FnOnce(&Connection) -> LaiResult<T> + Send + 'static,
        T: Send + 'static,
    {
        if !self.is_started() {
            return Err(LaiError::storage("database is not started"));
        }
        let inner = self.inner.clone();
        blocking(move || {
            let guard = inner.conn.lock().unwrap_or_else(PoisonError::into_inner);
            let conn = guard
                .as_ref()
                .ok_or_else(|| LaiError::storage("database is not open"))?;
            f(conn)
        })
        .await
    }

    /// [`run`](Self::run) for a closure that returns the raw SQLite result (tests, diagnostics).
    pub async fn run_raw<T, F>(&self, f: F) -> LaiResult<rusqlite::Result<T>>
    where
        F: FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        self.run(move |c| Ok(f(c))).await
    }

    pub async fn create_backup(&self) -> LaiResult<BackupInfo> {
        if !self.is_started() {
            return Err(LaiError::storage("database is not started"));
        }
        let inner = self.inner.clone();
        blocking(move || inner.backup_sync()).await
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> LaiResult<T> + Send + 'static,
) -> LaiResult<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| LaiError::internal(format!("database worker failed: {e}")))?
}

impl Inner {
    fn backup_sync(&self) -> LaiResult<BackupInfo> {
        let guard = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let conn = guard
            .as_ref()
            .ok_or_else(|| LaiError::storage("database is not open"))?;
        create_backup(conn, &self.backup_dir, self.config.backup_keep).map_err(|e| match e {
            OpenError::Sqlite(err) => {
                LaiError::storage("backup failed").detail("error", err.to_string())
            }
            OpenError::Lai(err) => err,
        })
    }

    fn close_sync(&self) {
        let mut guard = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(conn) = guard.take() else {
            return;
        };
        let maintenance = conn
            .execute_batch("PRAGMA optimize")
            .and_then(|_| conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())));
        if let Err(err) = maintenance {
            log::error!(target: LOG_TARGET, error = err.to_string().as_str(); "database.close_maintenance_failed");
        }
        if let Err((_, err)) = conn.close() {
            log::error!(target: LOG_TARGET, error = err.to_string().as_str(); "database.close_failed");
        }
    }

    fn open_checked(&self) -> Result<(Connection, String), OpenError> {
        let conn = open_connection(&self.path, &self.config)?;
        let integrity = run_integrity_check(&conn, self.config.startup_integrity_check)?;
        Ok((conn, integrity))
    }

    fn open_sync(&self) -> LaiResult<DatabaseStartupReport> {
        let mut recovery = RecoveryReport::none();
        let mut opened: Option<(Connection, String)> = None;
        if self.path.exists() {
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600));
            match self.open_checked() {
                Ok(pair) => opened = Some(pair),
                Err(err) => {
                    if !is_corruption(&err) {
                        return Err(match err {
                            OpenError::Sqlite(e) => LaiError::storage("could not open database")
                                .detail("error", e.to_string()),
                            OpenError::Lai(e) => e,
                        });
                    }
                    recovery = self.recover_sync(&err.to_string())?;
                }
            }
        }
        let (conn, integrity) = match opened {
            Some(pair) => pair,
            None => {
                if !self.path.exists() {
                    create_private_file(&self.path, false).map_err(|e| {
                        LaiError::storage("could not open database").detail("error", e.to_string())
                    })?;
                }
                self.open_checked().map_err(|e| match e {
                    OpenError::Sqlite(e) => {
                        LaiError::storage("could not open database").detail("error", e.to_string())
                    }
                    OpenError::Lai(e) => e,
                })?
            }
        };
        let mut guard = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let conn = &*guard.insert(conn);
        let caps = detect_capabilities(conn);
        if !caps.fts5 || !caps.json1 {
            return Err(LaiError::storage("SQLite build lacks required features")
                .detail("fts5", caps.fts5)
                .detail("json1", caps.json1));
        }
        let pending = self.runner.pending(conn)?;
        let mut pre_backup = None;
        if !pending.is_empty()
            && self.config.backup_before_migration
            && self.runner.schema_version(conn)? > 0
        {
            let info = create_backup(conn, &self.backup_dir, self.config.backup_keep).map_err(
                |e| match e {
                    OpenError::Sqlite(err) => {
                        LaiError::storage("backup failed").detail("error", err.to_string())
                    }
                    OpenError::Lai(err) => err,
                },
            )?;
            pre_backup = Some(info.path);
        }
        let applied = self.runner.migrate(conn)?;
        // The integrity check read the whole file through the page cache: give that memory back.
        let _ = conn.execute_batch("PRAGMA shrink_memory");
        let pragmas = read_pragmas(conn).map_err(|e| match e {
            OpenError::Sqlite(err) => crate::sql::db_error(err),
            OpenError::Lai(err) => err,
        })?;
        Ok(DatabaseStartupReport {
            path: self.path.clone(),
            sqlite_version: caps.sqlite_version,
            fts5_available: caps.fts5,
            json1_available: caps.json1,
            integrity,
            pragmas,
            recovery,
            applied_migrations: applied,
            schema_version: self.runner.schema_version(conn)?,
            pre_migration_backup: pre_backup,
        })
    }

    /// Quarantine the damaged files, then restore the newest valid backup or start fresh.
    fn recover_sync(&self, reason: &str) -> LaiResult<RecoveryReport> {
        let quarantined = quarantine_database(&self.path, &self.quarantine_dir)?;
        let names: Vec<String> = quarantined
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        log::error!(
            target: LOG_TARGET,
            reason = reason,
            quarantined = serde_json::to_string(&names).unwrap_or_default().as_str();
            "database.corruption_detected"
        );
        for backup in list_backups(&self.backup_dir) {
            if backup_is_valid(&backup) {
                restore_backup(&backup, &self.path).map_err(|e| match e {
                    OpenError::Sqlite(err) => LaiError::storage("could not restore backup")
                        .detail("error", err.to_string()),
                    OpenError::Lai(err) => err,
                })?;
                let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600));
                log::warn!(
                    target: LOG_TARGET,
                    backup = backup.display().to_string().as_str();
                    "database.restored_from_backup"
                );
                return Ok(RecoveryReport {
                    action: RecoveryAction::RestoredFromBackup,
                    reason: Some(reason.to_string()),
                    quarantined_files: quarantined,
                    restored_from: Some(backup),
                });
            }
            log::warn!(
                target: LOG_TARGET,
                backup = backup.display().to_string().as_str();
                "database.backup_invalid"
            );
        }
        log::warn!(target: LOG_TARGET, "database.reinitialized");
        Ok(RecoveryReport {
            action: RecoveryAction::Reinitialized,
            reason: Some(reason.to_string()),
            quarantined_files: quarantined,
            restored_from: None,
        })
    }
}

#[async_trait]
impl Component for SqliteDatabase {
    fn name(&self) -> &str {
        "database"
    }

    async fn start(&self) -> LaiResult<()> {
        SqliteDatabase::start(self).await
    }

    async fn stop(&self) -> LaiResult<()> {
        SqliteDatabase::stop(self).await
    }

    async fn check_health(&self) -> HealthCheck {
        SqliteDatabase::check_health(self).await
    }
}

#[async_trait]
impl BackupService for SqliteDatabase {
    async fn create_backup(&self) -> LaiResult<BackupInfo> {
        SqliteDatabase::create_backup(self).await
    }
}
