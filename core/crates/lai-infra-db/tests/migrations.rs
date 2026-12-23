//! Port of `tests/unit/test_migrations.py`: fresh apply, idempotency, transactional rollback,
//! tamper detection, FK + WAL. Plus: the bundled migrations are byte-identical to the Python
//! core's (same checksums), so either core opens the other's database.

use std::collections::BTreeSet;
use std::path::Path;

use lai_contracts::config::DatabaseConfig;
use lai_contracts::ErrorKind;
use lai_infra_db::sql::is_constraint;
use lai_infra_db::{load_migrations, open_connection, read_pragmas, Migration, MigrationRunner};
use rusqlite::Connection;
use serde_json::json;
use uuid::Uuid;

const EXPECTED_TABLES: [&str; 12] = [
    "schema_migrations",
    "settings",
    "audit_log",
    "memory_sessions",
    "memory_items",
    "memory_items_fts",
    "model_registry",
    "permission_grants",
    "accounts",
    "scheduled_tasks",
    "scheduled_task_runs",
    "site_logins",
];

fn conn(dir: &Path) -> Connection {
    open_connection(&dir.join("t.sqlite3"), &DatabaseConfig::default()).unwrap()
}

fn names(conn: &Connection, kind: &str) -> BTreeSet<String> {
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = ?")
        .unwrap();
    let rows = stmt
        .query_map([kind], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    rows
}

fn count(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}

fn runner() -> MigrationRunner {
    MigrationRunner::new(load_migrations().unwrap()).unwrap()
}

#[test]
fn migration_files_are_contiguous() {
    let migrations = load_migrations().unwrap();
    let versions: Vec<i64> = migrations.iter().map(|m| m.version).collect();
    assert_eq!(versions, (1..=migrations.len() as i64).collect::<Vec<_>>());
    let names: Vec<&str> = migrations.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "foundation",
            "memory_fts",
            "models_permissions",
            "agent_long_term_memory",
            "ui_notifications",
            "accounts",
            "scheduled_tasks",
            "scheduler_agent_link",
            "embedding_reindex",
            "site_logins",
            "local_only"
        ]
    );
    assert!(migrations.iter().all(|m| m.checksum().len() == 64));
}

#[test]
fn checksums_match_python_core() {
    // sha256 of the Python core's migrations/*.sql files (0001-0005), then the Rust-only ones.
    let expected = [
        "22e1193154e66a7302535ac377490c64630e494ad1cca34f11ac1f99cae7c3ba",
        "14243243e6ea2fdd3006138842dc56c39f5e31d9ef140f288ca61a3481377468",
        "bf23a74f16a5410dcf658292f363b1f7d8b21b8281c9a3f5a0d1f627f289e64b",
        "b621efa05b6d59caac669283ff23485daeb618a1d3a059b9cca8a7f1fc6a0408",
        "76380f604913e3e4118bbb50d6215ee4fe9b80cc4a2769cb960e57325720abf0",
        // Rust only (Phase 6 Account Hub): the Python core has no 0006.
        "4bc021f04fc2c13a719f359a6e5db8a0d18f9956ea526739f0e2c4e4926e32af",
        // Rust only (Phase 7 Task Scheduler).
        "0a0d46359fba3d456460a462e6bf23496dd0c4c018ada7f1e625af8b11e89d75",
        // Rust only (Phase 7): scheduled agent task recovery link.
        "14a8a5b6e867a033af5d3f18dc5440425a69bf3fc9602f6154193ab7b3fcae57",
        // Rust only (Phase 8.5): resumable embedding reindex jobs.
        "a67a8184876fe9538614189cc402ddcac2cfaac0a1f0664b59bd576bdbb52094",
        // Rust only: website sign-ins.
        "413df5ace0bdca0f86704f1d61c7c7700b7b79ecbf05a5419653cfe6e015f5e5",
        "da5764c52457ecc262d6b3e034ee13263bc170707cae38387bf46e8d58c0d8a1",
    ];
    let actual: Vec<String> = load_migrations()
        .unwrap()
        .iter()
        .map(|m| m.checksum())
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn fresh_database_applies_all() {
    let tmp = tempfile::tempdir().unwrap();
    let conn = conn(tmp.path());
    let runner = runner();
    assert_eq!(
        runner.migrate(&conn).unwrap(),
        vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]
    );
    let tables = names(&conn, "table");
    for t in EXPECTED_TABLES {
        assert!(tables.contains(t), "missing table {t}");
    }
    assert_eq!(runner.schema_version(&conn).unwrap(), 11);
    let mut stmt = conn
        .prepare("SELECT version, name, length(checksum) FROM schema_migrations")
        .unwrap();
    let rows: Vec<(i64, String, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            (1, "foundation".to_string(), 64),
            (2, "memory_fts".to_string(), 64),
            (3, "models_permissions".to_string(), 64),
            (4, "agent_long_term_memory".to_string(), 64),
            (5, "ui_notifications".to_string(), 64),
            (6, "accounts".to_string(), 64),
            (7, "scheduled_tasks".to_string(), 64),
            (8, "scheduler_agent_link".to_string(), 64),
            (9, "embedding_reindex".to_string(), 64),
            (10, "site_logins".to_string(), 64),
            (11, "local_only".to_string(), 64),
        ]
    );
    let indexes = names(&conn, "index");
    for i in [
        "idx_audit_log_occurred_at",
        "idx_audit_log_event_type",
        "idx_audit_log_request_id",
        "idx_memory_items_session",
        "idx_memory_items_live",
    ] {
        assert!(indexes.contains(i), "missing index {i}");
    }
}

fn schema_rows(conn: &Connection) -> Vec<(i64, String, String, String)> {
    let mut stmt = conn
        .prepare(
            "SELECT version, name, checksum, applied_at FROM schema_migrations ORDER BY version",
        )
        .unwrap();
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    rows
}

#[test]
fn rerun_is_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let conn = conn(tmp.path());
    let runner = runner();
    runner.migrate(&conn).unwrap();
    let before = schema_rows(&conn);
    assert!(runner.migrate(&conn).unwrap().is_empty());
    assert!(self::runner().migrate(&conn).unwrap().is_empty());
    assert_eq!(schema_rows(&conn), before);
}

#[test]
fn failed_migration_rolls_back_completely() {
    let tmp = tempfile::tempdir().unwrap();
    let conn = conn(tmp.path());
    let good = Migration::new(1, "good", "CREATE TABLE a (x INTEGER) STRICT;");
    let bad = Migration::new(
        2,
        "bad",
        "CREATE TABLE b (x INTEGER) STRICT;\nINSERT INTO nonexistent VALUES (1);",
    );
    let runner = MigrationRunner::new(vec![good, bad]).unwrap();
    let err = runner.migrate(&conn).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Migration);
    assert_eq!(err.details["version"], json!(2));
    let tables = names(&conn, "table");
    assert!(tables.contains("a"));
    assert!(
        !tables.contains("b"),
        "partial DDL of a failed migration must be rolled back"
    );
    assert_eq!(runner.schema_version(&conn).unwrap(), 1);
    assert!(conn.is_autocommit());
}

#[test]
fn modified_applied_migration_detected() {
    let tmp = tempfile::tempdir().unwrap();
    let conn = conn(tmp.path());
    MigrationRunner::new(vec![Migration::new(
        1,
        "one",
        "CREATE TABLE a (x INTEGER);",
    )])
    .unwrap()
    .migrate(&conn)
    .unwrap();
    let tampered = MigrationRunner::new(vec![Migration::new(
        1,
        "one",
        "CREATE TABLE a (x INTEGER, y TEXT);",
    )])
    .unwrap();
    let err = tampered.migrate(&conn).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Migration);
    assert!(err.message.contains("modified"), "{}", err.message);
}

#[test]
fn newer_schema_detected() {
    let tmp = tempfile::tempdir().unwrap();
    let conn = conn(tmp.path());
    MigrationRunner::new(vec![
        Migration::new(1, "one", "CREATE TABLE a (x);"),
        Migration::new(2, "two", "CREATE TABLE b (x);"),
    ])
    .unwrap()
    .migrate(&conn)
    .unwrap();
    let err = MigrationRunner::new(vec![Migration::new(1, "one", "CREATE TABLE a (x);")])
        .unwrap()
        .migrate(&conn)
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Migration);
    assert!(err.message.contains("newer"), "{}", err.message);
}

/// Python: a connection in legacy (implicit-transaction) mode is refused. Rust has no such mode;
/// the runner refuses a connection with an open transaction instead.
#[test]
fn requires_explicit_transaction_mode() {
    let tmp = tempfile::tempdir().unwrap();
    let legacy = Connection::open(tmp.path().join("l.sqlite3")).unwrap();
    legacy.execute_batch("BEGIN").unwrap();
    let err = runner().migrate(&legacy).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Migration);
}

#[test]
fn pragmas_wal_and_foreign_keys() {
    let tmp = tempfile::tempdir().unwrap();
    let conn = conn(tmp.path());
    let report = read_pragmas(&conn).unwrap();
    assert_eq!(report.journal_mode, "wal");
    assert!(report.foreign_keys);
    assert_eq!(report.synchronous, "FULL");
    assert_eq!(report.busy_timeout_ms, 5000);
}

#[test]
fn foreign_keys_enforced_and_cascade() {
    let tmp = tempfile::tempdir().unwrap();
    let conn = conn(tmp.path());
    runner().migrate(&conn).unwrap();
    let err = conn
        .execute(
            "INSERT INTO memory_items (session_id, role, content, token_count, created_at) \
             VALUES (?, 'user', 'hi', 1, '2026-01-01')",
            [Uuid::new_v4().to_string()],
        )
        .unwrap_err();
    assert!(is_constraint(&err));
    assert!(err.to_string().contains("FOREIGN KEY"), "{err}");
    let sid = Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO memory_sessions (id, created_at, updated_at) VALUES (?, 'x', 'x')",
        [&sid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_items (session_id, role, content, token_count, created_at) \
         VALUES (?, 'user', 'hello world', 2, 'x')",
        [&sid],
    )
    .unwrap();
    conn.execute("DELETE FROM memory_sessions WHERE id = ?", [&sid])
        .unwrap();
    assert_eq!(count(&conn, "SELECT count(*) FROM memory_items"), 0);
}

#[test]
fn check_constraints() {
    let tmp = tempfile::tempdir().unwrap();
    let conn = conn(tmp.path());
    runner().migrate(&conn).unwrap();
    let err = conn
        .execute(
            "INSERT INTO settings VALUES ('k', 'not json', 'x', 'y')",
            [],
        )
        .unwrap_err();
    assert!(is_constraint(&err));
    let err = conn
        .execute(
            "INSERT INTO audit_log (occurred_at, event_type, actor, outcome) VALUES ('x','e','a','maybe')",
            [],
        )
        .unwrap_err();
    assert!(is_constraint(&err));
}

#[test]
fn audit_log_is_append_only() {
    let tmp = tempfile::tempdir().unwrap();
    let conn = conn(tmp.path());
    runner().migrate(&conn).unwrap();
    conn.execute(
        "INSERT INTO audit_log (occurred_at, event_type, actor, outcome) VALUES ('x','e','a','success')",
        [],
    )
    .unwrap();
    for sql in ["UPDATE audit_log SET actor = 'b'", "DELETE FROM audit_log"] {
        let err = conn.execute(sql, []).unwrap_err();
        assert!(is_constraint(&err));
        assert!(err.to_string().contains("append-only"), "{err}");
    }
}

#[test]
fn fts5_index_tracks_items() {
    let tmp = tempfile::tempdir().unwrap();
    let conn = conn(tmp.path());
    runner().migrate(&conn).unwrap();
    let sid = Uuid::new_v4().to_string();
    conn.execute(
        "INSERT INTO memory_sessions (id, created_at, updated_at) VALUES (?, 'x', 'x')",
        [&sid],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_items (session_id, role, content, token_count, created_at) VALUES (?, 'user', ?, 3, 'x')",
        [&sid, "the quick brown fox"],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memory_items (session_id, role, content, token_count, created_at) VALUES (?, 'assistant', ?, 3, 'x')",
        [&sid, "회의는 내일 오후"],
    )
    .unwrap();
    let hit: Vec<i64> = {
        let mut stmt = conn
            .prepare("SELECT rowid FROM memory_items_fts WHERE memory_items_fts MATCH 'brown'")
            .unwrap();
        let rows = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        rows
    };
    assert_eq!(hit.len(), 1);
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM memory_items_fts WHERE memory_items_fts MATCH '내일'"
        ),
        1
    );
    conn.execute(
        "UPDATE memory_items SET content = 'lazy dog' WHERE id = ?",
        [hit[0]],
    )
    .unwrap();
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM memory_items_fts WHERE memory_items_fts MATCH 'brown'"
        ),
        0
    );
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM memory_items_fts WHERE memory_items_fts MATCH 'lazy'"
        ),
        1
    );
    conn.execute("DELETE FROM memory_items", []).unwrap();
    assert_eq!(
        count(
            &conn,
            "SELECT count(*) FROM memory_items_fts WHERE memory_items_fts MATCH 'lazy'"
        ),
        0
    );
    conn.execute(
        "INSERT INTO memory_items_fts (memory_items_fts) VALUES ('integrity-check')",
        [],
    )
    .unwrap();
}

/// What was said before there was a cloud model was said to an assistant that kept it on the Mac.
#[test]
fn upgrading_keeps_existing_conversations_on_the_mac() {
    let tmp = tempfile::tempdir().unwrap();
    let conn = conn(tmp.path());
    MigrationRunner::new(load_migrations().unwrap()[..10].to_vec())
        .unwrap()
        .migrate(&conn)
        .unwrap();
    let (used, blank) = ("a".repeat(36), "b".repeat(36));
    conn.execute_batch(&format!(
        "INSERT INTO memory_sessions VALUES ('{used}', NULL, 'x', 'x'), ('{blank}', NULL, 'x', 'x');
         INSERT INTO memory_items (session_id, role, content, token_count, created_at)
             VALUES ('{used}', 'user', 'hello', 1, 'x');"
    ))
    .unwrap();
    assert_eq!(runner().migrate(&conn).unwrap(), vec![11]);
    let marked = |id: &str| -> bool {
        conn.query_row(
            "SELECT local_only FROM memory_sessions WHERE id = ?",
            [id],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert!(marked(&used));
    assert!(!marked(&blank));
}
