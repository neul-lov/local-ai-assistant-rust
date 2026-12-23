//! Versioned, transactional, idempotent schema migrations.
//!
//! The `.sql` files are byte-for-byte copies of the Python core's
//! `lai_core/infrastructure/db/migrations/*.sql`, so versions and SHA-256 checksums recorded in
//! `schema_migrations` match and a database created by either core opens with the other.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use lai_contracts::errors::json_list;
use lai_contracts::storage::AppliedMigration;
use lai_contracts::{LaiError, LaiResult};
use regex::Regex;
use rusqlite::Connection;
use sha2::{Digest, Sha256};

use crate::sql::{now_iso, parse_ts, SqlResultExt};

/// The embedded migration files (name, text): 0001-0005 as shipped by the Python core, 0006 Rust only.
pub const MIGRATION_FILES: &[(&str, &str)] = &[
    (
        "0001_foundation.sql",
        include_str!("../migrations/0001_foundation.sql"),
    ),
    (
        "0002_memory_fts.sql",
        include_str!("../migrations/0002_memory_fts.sql"),
    ),
    (
        "0003_models_permissions.sql",
        include_str!("../migrations/0003_models_permissions.sql"),
    ),
    (
        "0004_agent_long_term_memory.sql",
        include_str!("../migrations/0004_agent_long_term_memory.sql"),
    ),
    (
        "0005_ui_notifications.sql",
        include_str!("../migrations/0005_ui_notifications.sql"),
    ),
    // Rust core only (Phase 6).
    (
        "0006_accounts.sql",
        include_str!("../migrations/0006_accounts.sql"),
    ),
    // Rust core only (Phase 7).
    (
        "0007_scheduled_tasks.sql",
        include_str!("../migrations/0007_scheduled_tasks.sql"),
    ),
    // Rust core only (Phase 7): scheduled agent task recovery link.
    (
        "0008_scheduler_agent_link.sql",
        include_str!("../migrations/0008_scheduler_agent_link.sql"),
    ),
    (
        "0009_embedding_reindex.sql",
        include_str!("../migrations/0009_embedding_reindex.sql"),
    ),
    (
        "0010_site_logins.sql",
        include_str!("../migrations/0010_site_logins.sql"),
    ),
    (
        "0011_local_only.sql",
        include_str!("../migrations/0011_local_only.sql"),
    ),
];

static FILENAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?P<version>\d{4})_(?P<name>[a-z0-9_]+)\.sql$").expect("regex"));

pub const SCHEMA_MIGRATIONS_DDL: &str = "
CREATE TABLE IF NOT EXISTS schema_migrations (
    version     INTEGER PRIMARY KEY NOT NULL CHECK (version > 0),
    name        TEXT NOT NULL,
    checksum    TEXT NOT NULL CHECK (length(checksum) = 64),
    applied_at  TEXT NOT NULL
) STRICT
";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Migration {
    pub version: i64,
    pub name: String,
    pub sql: String,
}

impl Migration {
    pub fn new(version: i64, name: impl Into<String>, sql: impl Into<String>) -> Self {
        Self {
            version,
            name: name.into(),
            sql: sql.into(),
        }
    }

    /// SHA-256 (hex) of the UTF-8 SQL text.
    pub fn checksum(&self) -> String {
        hex::encode(Sha256::digest(self.sql.as_bytes()))
    }
}

/// Load the `NNNN_name.sql` files; versions must be unique and contiguous from 1.
pub fn load_migrations() -> LaiResult<Vec<Migration>> {
    load_from(MIGRATION_FILES)
}

/// [`load_migrations`] over any list of `(file name, text)`.
pub fn load_from(files: &[(&str, &str)]) -> LaiResult<Vec<Migration>> {
    let mut found: Vec<Migration> = files
        .iter()
        .filter_map(|(file, sql)| {
            let caps = FILENAME_RE.captures(file)?;
            Some(Migration::new(
                caps["version"].parse().ok()?,
                &caps["name"],
                *sql,
            ))
        })
        .collect();
    found.sort_by_key(|m| m.version);
    let versions: Vec<i64> = found.iter().map(|m| m.version).collect();
    let expected: Vec<i64> = (1..=found.len() as i64).collect();
    if versions != expected {
        return Err(
            LaiError::migration("migration versions must be contiguous starting at 1")
                .detail("versions", json_list(versions)),
        );
    }
    Ok(found)
}

pub struct MigrationRunner {
    migrations: Vec<Migration>,
}

impl MigrationRunner {
    pub fn new(migrations: Vec<Migration>) -> LaiResult<Self> {
        let versions: Vec<i64> = migrations.iter().map(|m| m.version).collect();
        let mut sorted = versions.clone();
        sorted.sort();
        sorted.dedup();
        if versions != sorted {
            return Err(LaiError::migration("migrations must be sorted and unique"));
        }
        Ok(Self { migrations })
    }

    /// A runner over the embedded migrations.
    pub fn bundled() -> Self {
        Self {
            migrations: load_migrations().expect("embedded migrations are contiguous"),
        }
    }

    pub fn migrations(&self) -> &[Migration] {
        &self.migrations
    }

    pub fn latest_version(&self) -> i64 {
        self.migrations.last().map_or(0, |m| m.version)
    }

    pub fn ensure_table(&self, conn: &Connection) -> LaiResult<()> {
        conn.execute_batch(SCHEMA_MIGRATIONS_DDL).db()
    }

    pub fn applied(&self, conn: &Connection) -> LaiResult<BTreeMap<i64, AppliedMigration>> {
        self.ensure_table(conn)?;
        let mut stmt = conn
            .prepare("SELECT version, name, checksum, applied_at FROM schema_migrations ORDER BY version")
            .db()?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .db()?
            .collect::<rusqlite::Result<Vec<_>>>()
            .db()?;
        let mut out = BTreeMap::new();
        for (version, name, checksum, applied_at) in rows {
            out.insert(
                version,
                AppliedMigration {
                    version,
                    name,
                    checksum,
                    applied_at: parse_ts(&applied_at)?,
                },
            );
        }
        Ok(out)
    }

    fn verify(&self, applied: &BTreeMap<i64, AppliedMigration>) -> LaiResult<()> {
        let known: BTreeMap<i64, &Migration> =
            self.migrations.iter().map(|m| (m.version, m)).collect();
        let unknown: Vec<i64> = applied
            .keys()
            .copied()
            .filter(|v| !known.contains_key(v))
            .collect();
        if !unknown.is_empty() {
            return Err(
                LaiError::migration("database schema is newer than this application")
                    .detail("unknown_versions", json_list(unknown))
                    .detail("latest_known", self.latest_version()),
            );
        }
        for (version, record) in applied {
            let migration = known[version];
            if record.checksum != migration.checksum() {
                return Err(LaiError::migration(
                    "applied migration was modified after being applied",
                )
                .detail("version", *version)
                .detail("name", migration.name.clone()));
            }
        }
        Ok(())
    }

    pub fn pending(&self, conn: &Connection) -> LaiResult<Vec<Migration>> {
        let applied = self.applied(conn)?;
        self.verify(&applied)?;
        Ok(self
            .migrations
            .iter()
            .filter(|m| !applied.contains_key(&m.version))
            .cloned()
            .collect())
    }

    pub fn schema_version(&self, conn: &Connection) -> LaiResult<i64> {
        Ok(self.applied(conn)?.keys().max().copied().unwrap_or(0))
    }

    /// Apply pending migrations, each in its own `BEGIN IMMEDIATE` transaction.
    ///
    /// Re-checks the applied set inside the write lock so concurrent runners cannot apply a
    /// migration twice. Returns versions applied by this call.
    pub fn migrate(&self, conn: &Connection) -> LaiResult<Vec<i64>> {
        if !conn.is_autocommit() {
            // Python: "requires an autocommit=True connection" (no transaction may be open).
            return Err(LaiError::migration(
                "migration runner requires an autocommit=True connection",
            ));
        }
        let mut applied_now = Vec::new();
        for migration in self.pending(conn)? {
            conn.execute_batch("BEGIN IMMEDIATE").db()?;
            let result = (|| -> Result<bool, Failure> {
                let current = self.applied(conn).map_err(Failure::Lai)?;
                self.verify(&current).map_err(Failure::Lai)?;
                if current.contains_key(&migration.version) {
                    conn.execute_batch("ROLLBACK").map_err(Failure::Sqlite)?;
                    return Ok(false);
                }
                conn.execute_batch(&migration.sql)
                    .map_err(Failure::Sqlite)?;
                conn.execute(
                    "INSERT INTO schema_migrations (version, name, checksum, applied_at) VALUES (?, ?, ?, ?)",
                    rusqlite::params![migration.version, migration.name, migration.checksum(), now_iso()],
                )
                .map_err(Failure::Sqlite)?;
                let violations = {
                    let mut stmt = conn
                        .prepare("PRAGMA foreign_key_check")
                        .map_err(Failure::Sqlite)?;
                    let mut rows = stmt.query([]).map_err(Failure::Sqlite)?;
                    let mut n = 0i64;
                    while rows.next().map_err(Failure::Sqlite)?.is_some() {
                        n += 1;
                    }
                    n
                };
                if violations > 0 {
                    return Err(Failure::Lai(
                        LaiError::migration("migration left foreign key violations")
                            .detail("version", migration.version)
                            .detail("violations", violations),
                    ));
                }
                conn.execute_batch("COMMIT").map_err(Failure::Sqlite)?;
                Ok(true)
            })();
            match result {
                Ok(true) => applied_now.push(migration.version),
                Ok(false) => continue,
                Err(failure) => {
                    if !conn.is_autocommit() {
                        let _ = conn.execute_batch("ROLLBACK");
                    }
                    return Err(match failure {
                        Failure::Lai(err) => err,
                        Failure::Sqlite(err) => LaiError::migration(format!(
                            "migration {:04}_{} failed",
                            migration.version, migration.name
                        ))
                        .detail("version", migration.version)
                        .detail("error", err.to_string()),
                    });
                }
            }
        }
        Ok(applied_now)
    }
}

enum Failure {
    Lai(LaiError),
    Sqlite(rusqlite::Error),
}
