//! Port of `tests/unit/test_database.py`: startup checks, backups, corruption recovery,
//! repositories.

use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;

use lai_contracts::audit::{AuditEvent, AuditOutcome, AuditReader, AuditSink};
use lai_contracts::config::DatabaseConfig;
use lai_contracts::storage::{RecoveryAction, SettingsStore};
use lai_contracts::{ErrorKind, JsonMap, JsonValue};
use lai_infra_db::maintenance::list_backups;
use lai_infra_db::{
    is_corruption_error, load_migrations, MigrationRunner, SqliteAuditLog, SqliteDatabase,
    SqliteSettingsStore,
};
use serde_json::json;

fn config() -> DatabaseConfig {
    DatabaseConfig {
        backup_on_shutdown: false,
        ..DatabaseConfig::default()
    }
}

fn make_db_with(root: &Path, config: DatabaseConfig) -> Arc<SqliteDatabase> {
    Arc::new(SqliteDatabase::new(
        root.join("data").join("lai.sqlite3"),
        root.join("backups"),
        root.join("quarantine"),
        config,
    ))
}

fn make_db(root: &Path) -> Arc<SqliteDatabase> {
    make_db_with(root, config())
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn event(event_type: &str, actor: &str, outcome: AuditOutcome) -> AuditEvent {
    AuditEvent::new(event_type, actor, outcome)
}

#[tokio::test]
async fn startup_report() {
    let tmp = tempfile::tempdir().unwrap();
    let db = make_db(tmp.path());
    db.start().await.unwrap();
    let report = db.startup_report().expect("report");
    assert_eq!(
        report.applied_migrations,
        vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]
    );
    assert_eq!(report.schema_version, 11);
    assert_eq!(report.integrity, "ok");
    assert!(report.fts5_available && report.json1_available);
    assert_eq!(report.pragmas.journal_mode, "wal");
    assert!(report.pragmas.foreign_keys);
    assert_eq!(report.recovery.action, RecoveryAction::None);
    assert_eq!(mode(db.path()), 0o600);
    assert!(db.check_health().await.healthy);
    db.stop().await.unwrap();
    assert!(!db.check_health().await.healthy);
}

#[tokio::test]
async fn restart_applies_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let db = make_db(tmp.path());
    db.start().await.unwrap();
    db.stop().await.unwrap();
    let db2 = make_db(tmp.path());
    db2.start().await.unwrap();
    let report = db2.startup_report().unwrap();
    assert!(report.applied_migrations.is_empty());
    assert!(report.pre_migration_backup.is_none());
    db2.stop().await.unwrap();
}

#[tokio::test]
async fn backup_uses_backup_api_and_prunes() {
    let tmp = tempfile::tempdir().unwrap();
    let db = make_db_with(
        tmp.path(),
        DatabaseConfig {
            backup_keep: 2,
            ..config()
        },
    );
    db.start().await.unwrap();
    let audit = SqliteAuditLog::new(db.clone());
    audit
        .record(event("t.one", "test", AuditOutcome::Success))
        .await
        .unwrap();
    let mut infos = Vec::new();
    for _ in 0..3 {
        infos.push(db.create_backup().await.unwrap());
    }
    db.stop().await.unwrap();
    let backups = list_backups(&tmp.path().join("backups"));
    assert_eq!(backups.len(), 2);
    assert_eq!(backups[0], infos[2].path);
    assert_eq!(mode(&backups[0]), 0o600);
    let check = rusqlite::Connection::open(&backups[0]).unwrap();
    let integrity: String = check
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    let mut stmt = check.prepare("SELECT event_type FROM audit_log").unwrap();
    let events: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(events, vec!["t.one".to_string()]);
}

#[tokio::test]
async fn shutdown_backup() {
    let tmp = tempfile::tempdir().unwrap();
    let db = make_db_with(
        tmp.path(),
        DatabaseConfig {
            backup_on_shutdown: true,
            ..config()
        },
    );
    db.start().await.unwrap();
    db.stop().await.unwrap();
    assert_eq!(list_backups(&tmp.path().join("backups")).len(), 1);
}

async fn seed(root: &Path, marker: &str) {
    let db = make_db(root);
    db.start().await.unwrap();
    SqliteAuditLog::new(db.clone())
        .record(event(marker, "test", AuditOutcome::Success))
        .await
        .unwrap();
    db.stop().await.unwrap();
}

fn corrupt_header(path: &Path) {
    let mut fh = OpenOptions::new().write(true).open(path).unwrap();
    fh.write_all(&b"\x00garbage-not-sqlite".repeat(8)).unwrap();
}

/// Overwrite everything after the first page with pseudo-random bytes (Python: `os.urandom`).
fn corrupt_pages(path: &Path) {
    let size = fs::metadata(path).unwrap().len() as usize;
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let garbage: Vec<u8> = (0..size - 4096)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect();
    let mut fh = OpenOptions::new().write(true).open(path).unwrap();
    fh.seek(SeekFrom::Start(4096)).unwrap();
    fh.write_all(&garbage).unwrap();
}

async fn recovery_restores_latest_backup(corrupt: fn(&Path)) {
    let tmp = tempfile::tempdir().unwrap();
    seed(tmp.path(), "before.backup").await;
    let db = make_db(tmp.path());
    db.start().await.unwrap();
    db.create_backup().await.unwrap();
    SqliteAuditLog::new(db.clone())
        .record(event("after.backup", "t", AuditOutcome::Success))
        .await
        .unwrap();
    db.stop().await.unwrap();
    corrupt(db.path());

    let recovered = make_db(tmp.path());
    recovered.start().await.unwrap();
    let report = recovered.startup_report().unwrap();
    assert_eq!(report.recovery.action, RecoveryAction::RestoredFromBackup);
    assert!(!report.recovery.quarantined_files.is_empty());
    assert!(report.recovery.quarantined_files.iter().all(|p| p.exists()));
    let events: Vec<String> = SqliteAuditLog::new(recovered.clone())
        .recent(100, None)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.event_type)
        .collect();
    assert!(events.contains(&"before.backup".to_string()));
    // Written after the backup: lost, as expected.
    assert!(!events.contains(&"after.backup".to_string()));
    recovered.stop().await.unwrap();
}

#[tokio::test]
async fn recovery_restores_latest_backup_header() {
    recovery_restores_latest_backup(corrupt_header).await;
}

#[tokio::test]
async fn recovery_restores_latest_backup_pages() {
    recovery_restores_latest_backup(corrupt_pages).await;
}

fn find_named(dir: &Path, name: &str, out: &mut Vec<std::path::PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            find_named(&path, name, out);
        } else if path.file_name().and_then(|n| n.to_str()) == Some(name) {
            out.push(path);
        }
    }
}

#[tokio::test]
async fn recovery_without_backup_reinitializes() {
    let tmp = tempfile::tempdir().unwrap();
    seed(tmp.path(), "seeded").await;
    corrupt_header(&tmp.path().join("data").join("lai.sqlite3"));
    let db = make_db(tmp.path());
    db.start().await.unwrap();
    let report = db.startup_report().unwrap();
    assert_eq!(report.recovery.action, RecoveryAction::Reinitialized);
    assert_eq!(report.schema_version, 11);
    assert!(SqliteAuditLog::new(db.clone())
        .recent(100, None)
        .await
        .unwrap()
        .is_empty());
    let mut quarantined = Vec::new();
    find_named(
        &tmp.path().join("quarantine"),
        "lai.sqlite3",
        &mut quarantined,
    );
    assert_eq!(quarantined.len(), 1);
    db.stop().await.unwrap();
}

#[tokio::test]
async fn corrupt_backups_are_skipped() {
    let tmp = tempfile::tempdir().unwrap();
    seed(tmp.path(), "x").await;
    fs::create_dir_all(tmp.path().join("backups")).unwrap();
    fs::write(
        tmp.path()
            .join("backups")
            .join("lai-99999999T999999999999Z.sqlite3"),
        b"junk".repeat(1000),
    )
    .unwrap();
    corrupt_header(&tmp.path().join("data").join("lai.sqlite3"));
    let db = make_db(tmp.path());
    db.start().await.unwrap();
    assert_eq!(
        db.startup_report().unwrap().recovery.action,
        RecoveryAction::Reinitialized
    );
    db.stop().await.unwrap();
}

#[test]
fn corruption_classification() {
    let notadb = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(26),
        Some("file is not a database".into()),
    );
    let locked = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(5),
        Some("database is locked".into()),
    );
    assert!(is_corruption_error(&notadb));
    assert!(!is_corruption_error(&locked));
}

#[tokio::test]
async fn pre_migration_backup_when_upgrading() {
    let tmp = tempfile::tempdir().unwrap();
    let first = load_migrations().unwrap()[..1].to_vec();
    let db = SqliteDatabase::with_runner(
        tmp.path().join("data").join("lai.sqlite3"),
        tmp.path().join("backups"),
        tmp.path().join("quarantine"),
        config(),
        MigrationRunner::new(first).unwrap(),
    );
    db.start().await.unwrap();
    db.stop().await.unwrap();
    let upgraded = make_db(tmp.path());
    upgraded.start().await.unwrap();
    let report = upgraded.startup_report().unwrap();
    assert_eq!(
        report.applied_migrations,
        vec![2, 3, 4, 5, 6, 7, 8, 9, 10, 11]
    );
    assert!(report.pre_migration_backup.as_ref().unwrap().exists());
    upgraded.stop().await.unwrap();
}

#[tokio::test]
async fn run_before_start_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let err = make_db(tmp.path())
        .run(|c| {
            c.execute_batch("SELECT 1")
                .map_err(lai_infra_db::sql::db_error)
        })
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Storage);
}

#[tokio::test]
async fn audit_log_redacts_secrets() {
    let tmp = tempfile::tempdir().unwrap();
    let db = make_db(tmp.path());
    db.start().await.unwrap();
    let audit = SqliteAuditLog::new(db.clone());
    let details: JsonMap = serde_json::from_value(
        json!({"token": "super-secret-value", "nested": {"password": "pw"}, "ok": 1}),
    )
    .unwrap();
    audit
        .record(event("test.secret", "t", AuditOutcome::Failure).with_details(details))
        .await
        .unwrap();
    let records = audit.recent(100, Some("test.secret".into())).await.unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(
        JsonValue::Object(records[0].details.clone()),
        json!({"token": "[REDACTED]", "nested": {"password": "[REDACTED]"}, "ok": 1})
    );
    let raw: Vec<String> = db
        .run(|c| {
            let mut stmt = c
                .prepare("SELECT details_json FROM audit_log")
                .map_err(lai_infra_db::sql::db_error)?;
            let rows = stmt
                .query_map([], |r| r.get(0))
                .and_then(|rows| rows.collect::<Result<Vec<String>, _>>())
                .map_err(lai_infra_db::sql::db_error)?;
            Ok(rows)
        })
        .await
        .unwrap();
    assert!(!raw.concat().contains("super-secret-value"));
    db.stop().await.unwrap();
}

#[tokio::test]
async fn settings_store() {
    let tmp = tempfile::tempdir().unwrap();
    let db = make_db(tmp.path());
    db.start().await.unwrap();
    let store = SqliteSettingsStore::new(db.clone());
    assert_eq!(
        store.get("memory.context_token_budget").await.unwrap(),
        json!(100_000)
    );
    store
        .set("memory.context_token_budget", json!(50_000), "test")
        .await
        .unwrap();
    assert_eq!(
        store.get("memory.context_token_budget").await.unwrap(),
        json!(50_000)
    );
    store
        .set("ui.launch_at_login", json!(true), "test")
        .await
        .unwrap();
    assert_eq!(
        store.all().await.unwrap()["ui.launch_at_login"],
        json!(true)
    );
    let kind = |r: Result<(), lai_contracts::LaiError>| r.unwrap_err().kind;
    assert_eq!(
        kind(
            store
                .set("memory.context_token_budget", json!(5), "test")
                .await
        ),
        ErrorKind::Storage
    );
    assert_eq!(
        kind(store.set("ui.launch_at_login", json!("yes"), "test").await),
        ErrorKind::Storage
    );
    assert_eq!(
        kind(store.set("unknown.setting", json!(1), "test").await),
        ErrorKind::NotFound
    );
    assert_eq!(
        kind(
            store
                .set("google.refresh_token", json!("abc"), "test")
                .await
        ),
        ErrorKind::PermissionDenied
    );
    assert_eq!(
        store.get("nope").await.unwrap_err().kind,
        ErrorKind::NotFound
    );
    db.stop().await.unwrap();
}
