//! Integrity checking, online backup (SQLite backup API) and corruption recovery.

use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use chrono::Utc;
use lai_contracts::config::IntegrityCheckMode;
use lai_contracts::errors::json_list;
use lai_contracts::storage::BackupInfo;
use lai_contracts::{LaiError, LaiResult, Timestamp};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags};

use crate::connection::OpenError;

pub const BACKUP_PREFIX: &str = "lai-";
pub const BACKUP_SUFFIX: &str = ".sqlite3";
pub const SIDECAR_SUFFIXES: &[&str] = &["-wal", "-shm", "-journal"];

/// Return `"ok"` or a `DatabaseCorruptError` with the problems found.
pub fn run_integrity_check(conn: &Connection, mode: IntegrityCheckMode) -> LaiResult<String> {
    let pragma = match mode {
        IntegrityCheckMode::Quick => "quick_check",
        IntegrityCheckMode::Full => "integrity_check",
    };
    let messages = query_strings(conn, &format!("PRAGMA {pragma}")).map_err(|e| {
        LaiError::database_corrupt(format!("{pragma} could not run")).detail("error", e.to_string())
    })?;
    if messages != ["ok"] {
        return Err(
            LaiError::database_corrupt(format!("{pragma} reported problems"))
                .detail("problems", json_list(messages.into_iter().take(20))),
        );
    }
    let violations = count_rows(conn, "PRAGMA foreign_key_check").map_err(|e| {
        LaiError::database_corrupt("foreign_key_check failed").detail("error", e.to_string())
    })?;
    if violations > 0 {
        return Err(LaiError::database_corrupt("foreign key violations present")
            .detail("violations", violations as i64));
    }
    Ok("ok".into())
}

fn query_strings(conn: &Connection, sql: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], |r| {
        Ok(match r.get::<_, rusqlite::types::Value>(0)? {
            rusqlite::types::Value::Text(t) => t,
            other => format!("{other:?}"),
        })
    })?;
    rows.collect()
}

fn count_rows(conn: &Connection, sql: &str) -> rusqlite::Result<usize> {
    let mut stmt = conn.prepare(sql)?;
    let mut rows = stmt.query([])?;
    let mut n = 0;
    while rows.next()?.is_some() {
        n += 1;
    }
    Ok(n)
}

/// `datetime.now(UTC).strftime("%Y%m%dT%H%M%S%fZ")`.
pub fn timestamp_name() -> String {
    Utc::now().format("%Y%m%dT%H%M%S%6fZ").to_string()
}

fn fsync_dir(path: &Path) -> std::io::Result<()> {
    File::open(path)?.sync_all()
}

/// Create a new private (0600) file; fails if it exists or is a symlink.
pub fn create_private_file(path: &Path, exclusive: bool) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW);
    if exclusive {
        options.create_new(true);
    } else {
        options.create(true);
    }
    drop(options.open(path)?);
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

fn io_err(err: std::io::Error) -> OpenError {
    OpenError::Lai(LaiError::storage("backup failed").detail("error", err.to_string()))
}

/// Copy all pages from `source` into `dest` (the backup API with `pages=-1`).
fn copy_database(source: &Connection, dest: &mut Connection) -> rusqlite::Result<()> {
    let backup = Backup::new(source, dest)?;
    loop {
        match backup.step(-1)? {
            StepResult::Done => return Ok(()),
            _ => std::thread::sleep(std::time::Duration::from_millis(250)),
        }
    }
}

/// Copy a consistent snapshot using the SQLite backup API.
///
/// Written to a `.partial` file (0600), integrity-checked, fsynced, then atomically renamed. Old
/// backups beyond `keep` are pruned.
pub fn create_backup(
    source: &Connection,
    backup_dir: &Path,
    keep: i64,
) -> Result<BackupInfo, OpenError> {
    let created = Timestamp::now();
    let final_path = backup_dir.join(format!(
        "{BACKUP_PREFIX}{}{BACKUP_SUFFIX}",
        timestamp_name()
    ));
    let partial = final_path.with_file_name(format!(
        "{}.partial",
        final_path.file_name().unwrap_or_default().to_string_lossy()
    ));
    create_private_file(&partial, true).map_err(io_err)?;
    let result = (|| -> Result<(), OpenError> {
        {
            let mut dest = Connection::open(&partial)?;
            copy_database(source, &mut dest)?;
            dest.query_row("PRAGMA journal_mode = DELETE", [], |_| Ok(()))?;
            let result = query_strings(&dest, "PRAGMA integrity_check")?;
            if result != ["ok"] {
                return Err(LaiError::storage("backup failed its integrity check")
                    .detail("path", partial.display().to_string())
                    .into());
            }
            dest.close().map_err(|(_, e)| e)?;
        }
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(&partial)
            .and_then(|f| f.sync_all())
            .map_err(io_err)?;
        fs::set_permissions(&partial, fs::Permissions::from_mode(0o600)).map_err(io_err)?;
        fs::rename(&partial, &final_path).map_err(io_err)?;
        fsync_dir(backup_dir).map_err(io_err)?;
        Ok(())
    })();
    if let Err(err) = result {
        let _ = fs::remove_file(&partial);
        return Err(err);
    }
    prune_backups(backup_dir, keep);
    let size_bytes = fs::metadata(&final_path).map_err(io_err)?.len();
    Ok(BackupInfo {
        path: final_path,
        size_bytes,
        created_at: created,
    })
}

/// Backups sorted newest first (timestamped names sort chronologically).
pub fn list_backups(backup_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(backup_dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(BACKUP_PREFIX) && n.ends_with(BACKUP_SUFFIX))
        })
        .collect();
    files.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    files
}

pub fn prune_backups(backup_dir: &Path, keep: i64) -> Vec<PathBuf> {
    let removed: Vec<PathBuf> = list_backups(backup_dir)
        .into_iter()
        .skip(keep.max(0) as usize)
        .collect();
    for path in &removed {
        let _ = fs::remove_file(path);
    }
    removed
}

fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(_) => {
            // Across file systems (shutil.move falls back to copy + delete).
            fs::copy(from, to)?;
            fs::remove_file(from)
        }
    }
}

/// Move the database and its sidecar files into a fresh timestamped folder.
pub fn quarantine_database(db_path: &Path, quarantine_root: &Path) -> LaiResult<Vec<PathBuf>> {
    let target_dir = quarantine_root.join(timestamp_name());
    let io = |e: std::io::Error| {
        LaiError::storage("could not quarantine database").detail("error", e.to_string())
    };
    fs::DirBuilder::new()
        .recursive(false)
        .mode(0o700)
        .create(&target_dir)
        .or_else(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&target_dir)
            } else {
                Err(e)
            }
        })
        .map_err(io)?;
    let name = db_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();
    let mut candidates = vec![db_path.to_path_buf()];
    candidates.extend(
        SIDECAR_SUFFIXES
            .iter()
            .map(|s| db_path.with_file_name(format!("{name}{s}"))),
    );
    let mut moved = Vec::new();
    for candidate in candidates {
        if candidate.exists() {
            let dest = target_dir.join(candidate.file_name().unwrap_or_default());
            move_file(&candidate, &dest).map_err(io)?;
            moved.push(dest);
        }
    }
    Ok(moved)
}

fn open_read_only(path: &Path) -> rusqlite::Result<Connection> {
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_URI,
    )
}

pub fn backup_is_valid(path: &Path) -> bool {
    let Ok(conn) = open_read_only(path) else {
        return false;
    };
    matches!(query_strings(&conn, "PRAGMA integrity_check"), Ok(rows) if rows == ["ok"])
}

/// Restore `backup_path` into a new database file at `db_path` via the backup API.
pub fn restore_backup(backup_path: &Path, db_path: &Path) -> Result<(), OpenError> {
    if db_path.exists() {
        return Err(
            LaiError::storage("refusing to restore over an existing database")
                .detail("path", db_path.display().to_string())
                .into(),
        );
    }
    create_private_file(db_path, true).map_err(|e| {
        OpenError::Lai(LaiError::storage("could not restore backup").detail("error", e.to_string()))
    })?;
    let src = open_read_only(backup_path)?;
    let mut dest = Connection::open(db_path)?;
    copy_database(&src, &mut dest)?;
    Ok(())
}
