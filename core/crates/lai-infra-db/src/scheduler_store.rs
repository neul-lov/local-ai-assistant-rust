//! Scheduled tasks and their execution slots (Phase 7).
//!
//! `claim_slot` is the heart of the duplicate-run guard: the run row for
//! `(task_id, scheduled_for)` is inserted (or an interrupted/failed one is retried, raising
//! `attempt`) inside `BEGIN IMMEDIATE` before anything executes. `UNIQUE (task_id, scheduled_for)`
//! makes a second claim of the same slot return `None`, across concurrent callers, restarts and
//! sleep/wake.

use std::sync::Arc;

use async_trait::async_trait;
use lai_contracts::base::{JsonMap, JsonValue, Timestamp};
use lai_contracts::components::scheduler::{
    RetryPolicy, ScheduledTask, SchedulerStore, TaskRun, TaskRunStatus, TaskSpec, TaskStatus,
    TaskTrigger,
};
use lai_contracts::{LaiError, LaiResult};
use rusqlite::params;
use rusqlite::OptionalExtension;
use uuid::Uuid;

use crate::database::SqliteDatabase;
use crate::sql::{
    is_constraint, iso, iso_opt, parse_enum, parse_json, parse_ts, parse_ts_opt, parse_uuid,
    parse_uuid_opt, storage_error, transaction, CachedSql, SqlResultExt,
};

const TASK_COLUMNS: &str = "id, name, kind, trigger_json, arguments_json, retry_json, \
    max_runtime_seconds, priority, enabled, paused, expires_at, next_run_at, last_run_at, status, \
    attempts, last_error, run_count, idempotency_key, created_at, updated_at";
const RUN_COLUMNS: &str =
    "id, task_id, scheduled_for, attempt, status, started_at, finished_at, error, result_json, agent_task_id";

type TaskRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    i64,
    i64,
    i64,
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    i64,
    Option<String>,
    i64,
    Option<String>,
    String,
    String,
);

type RunRow = (
    String,
    String,
    String,
    i64,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
);

fn read_task_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<TaskRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
        r.get(8)?,
        r.get(9)?,
        r.get(10)?,
        r.get(11)?,
        r.get(12)?,
        r.get(13)?,
        r.get(14)?,
        r.get(15)?,
        r.get(16)?,
        r.get(17)?,
        r.get(18)?,
        r.get(19)?,
    ))
}

fn read_run_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RunRow> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
        r.get(8)?,
        r.get(9)?,
    ))
}

fn to_task(row: TaskRow) -> LaiResult<ScheduledTask> {
    let (
        id,
        name,
        kind,
        trigger_json,
        arguments_json,
        retry_json,
        max_runtime_seconds,
        priority,
        enabled,
        paused,
        expires_at,
        next_run_at,
        last_run_at,
        status,
        attempts,
        last_error,
        run_count,
        idempotency_key,
        created_at,
        updated_at,
    ) = row;
    let trigger: TaskTrigger = serde_json::from_str(&trigger_json)
        .map_err(|e| LaiError::storage("bad trigger_json").detail("error", e.to_string()))?;
    let arguments: JsonMap = serde_json::from_str(&arguments_json)
        .map_err(|e| LaiError::storage("bad arguments_json").detail("error", e.to_string()))?;
    let retry: RetryPolicy = serde_json::from_str(&retry_json)
        .map_err(|e| LaiError::storage("bad retry_json").detail("error", e.to_string()))?;
    let spec = TaskSpec {
        name,
        kind,
        trigger,
        arguments,
        max_runtime_seconds,
        expires_at: parse_ts_opt(expires_at)?,
        priority,
        enabled: enabled != 0,
        retry,
        idempotency_key,
    };
    Ok(ScheduledTask {
        id: parse_uuid(&id)?,
        spec,
        status: parse_enum(&status)?,
        paused: paused != 0,
        next_run_at: parse_ts_opt(next_run_at)?,
        last_run_at: parse_ts_opt(last_run_at)?,
        attempts,
        last_error,
        run_count,
        created_at: parse_ts(&created_at)?,
        updated_at: parse_ts(&updated_at)?,
    })
}

fn to_run(row: RunRow) -> LaiResult<TaskRun> {
    let (
        id,
        task_id,
        scheduled_for,
        attempt,
        status,
        started_at,
        finished_at,
        error,
        result_json,
        agent_task_id,
    ) = row;
    Ok(TaskRun {
        id: parse_uuid(&id)?,
        task_id: parse_uuid(&task_id)?,
        scheduled_for: parse_ts(&scheduled_for)?,
        attempt,
        status: parse_enum(&status)?,
        started_at: parse_ts(&started_at)?,
        finished_at: parse_ts_opt(finished_at)?,
        error,
        result: parse_json(&result_json)?,
        agent_task_id: parse_uuid_opt(agent_task_id)?,
    })
}

fn json_col<T: serde::Serialize>(value: &T, what: &str) -> LaiResult<String> {
    serde_json::to_string(value)
        .map_err(|e| LaiError::internal(format!("bad {what}")).detail("error", e.to_string()))
}

fn is_paused(task: &ScheduledTask) -> bool {
    task.paused || !task.spec.enabled || task.status == TaskStatus::Paused
}

fn insert_task(conn: &rusqlite::Connection, t: &ScheduledTask) -> rusqlite::Result<usize> {
    let trigger = serde_json::to_string(&t.spec.trigger).unwrap_or_else(|_| "{}".into());
    let arguments = serde_json::to_string(&t.spec.arguments).unwrap_or_else(|_| "{}".into());
    let retry = serde_json::to_string(&t.spec.retry).unwrap_or_else(|_| "{}".into());
    let paused = is_paused(t);
    conn.execute_cached(
        "INSERT INTO scheduled_tasks (id, name, kind, trigger_json, arguments_json, retry_json, \
         max_runtime_seconds, priority, enabled, paused, expires_at, next_run_at, last_run_at, \
         status, attempts, last_error, run_count, idempotency_key, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            t.id.to_string(),
            t.spec.name,
            t.spec.kind,
            trigger,
            arguments,
            retry,
            t.spec.max_runtime_seconds,
            t.spec.priority,
            i64::from(t.spec.enabled && !paused),
            i64::from(paused),
            iso_opt(t.spec.expires_at.as_ref()),
            iso_opt(t.next_run_at.as_ref()),
            iso_opt(t.last_run_at.as_ref()),
            t.status.as_str(),
            t.attempts,
            t.last_error,
            t.run_count,
            t.spec.idempotency_key,
            iso(&t.created_at),
            iso(&t.updated_at),
        ],
    )
}

fn update_task_row(conn: &rusqlite::Connection, t: &ScheduledTask) -> rusqlite::Result<usize> {
    let trigger = serde_json::to_string(&t.spec.trigger).unwrap_or_else(|_| "{}".into());
    let arguments = serde_json::to_string(&t.spec.arguments).unwrap_or_else(|_| "{}".into());
    let retry = serde_json::to_string(&t.spec.retry).unwrap_or_else(|_| "{}".into());
    let paused = is_paused(t);
    let enabled = t.spec.enabled && !paused;
    conn.execute_cached(
        "UPDATE scheduled_tasks SET name = ?, kind = ?, trigger_json = ?, arguments_json = ?, \
         retry_json = ?, max_runtime_seconds = ?, priority = ?, enabled = ?, paused = ?, \
         expires_at = ?, next_run_at = ?, last_run_at = ?, status = ?, attempts = ?, \
         last_error = ?, run_count = ?, updated_at = ? WHERE id = ?",
        params![
            t.spec.name,
            t.spec.kind,
            trigger,
            arguments,
            retry,
            t.spec.max_runtime_seconds,
            t.spec.priority,
            i64::from(enabled),
            i64::from(paused),
            iso_opt(t.spec.expires_at.as_ref()),
            iso_opt(t.next_run_at.as_ref()),
            iso_opt(t.last_run_at.as_ref()),
            t.status.as_str(),
            t.attempts,
            t.last_error,
            t.run_count,
            iso(&t.updated_at),
            t.id.to_string(),
        ],
    )
}

fn task_by_id(conn: &rusqlite::Connection, id: &str) -> LaiResult<Option<ScheduledTask>> {
    let row = conn
        .query_row_cached(
            &format!("SELECT {TASK_COLUMNS} FROM scheduled_tasks WHERE id = ?"),
            [id],
            read_task_row,
        )
        .optional()
        .db()?;
    row.map(to_task).transpose()
}

fn run_by_id_raw(conn: &rusqlite::Connection, id: &str) -> LaiResult<Option<TaskRun>> {
    let row = conn
        .query_row_cached(
            &format!("SELECT {RUN_COLUMNS} FROM scheduled_task_runs WHERE id = ?"),
            [id],
            read_run_row,
        )
        .optional()
        .db()?;
    row.map(to_run).transpose()
}

fn run_by_slot_raw(
    conn: &rusqlite::Connection,
    task_id: &str,
    scheduled_for: &str,
) -> LaiResult<Option<TaskRun>> {
    let row = conn
        .query_row_cached(
            &format!(
                "SELECT {RUN_COLUMNS} FROM scheduled_task_runs WHERE task_id = ? AND scheduled_for = ?"
            ),
            params![task_id, scheduled_for],
            read_run_row,
        )
        .optional()
        .db()?;
    row.map(to_run).transpose()
}

pub struct SqliteSchedulerStore {
    db: Arc<SqliteDatabase>,
}

impl SqliteSchedulerStore {
    pub fn new(db: Arc<SqliteDatabase>) -> Self {
        Self { db }
    }
}

#[async_trait]
impl SchedulerStore for SqliteSchedulerStore {
    async fn create_task(&self, task: ScheduledTask) -> LaiResult<ScheduledTask> {
        let t = task.clone();
        let stored = self
            .db
            .run(move |conn| {
                transaction(conn, |conn| match insert_task(conn, &t) {
                    Ok(_) => Ok(()),
                    Err(e) if is_constraint(&e) => {
                        if let Some(key) = &t.spec.idempotency_key {
                            let existing: Option<String> = conn
                                .query_row_cached(
                                    "SELECT id FROM scheduled_tasks WHERE idempotency_key = ?",
                                    [key],
                                    |r| r.get(0),
                                )
                                .optional()
                                .db()?;
                            if let Some(existing) = existing {
                                return Err(LaiError::conflict(
                                    "a scheduled task with this idempotency key already exists",
                                )
                                .detail("idempotency_key", key.clone())
                                .detail("task_id", existing));
                            }
                        }
                        Err(storage_error("could not store scheduled task", &e))
                    }
                    Err(e) => Err(storage_error("could not store scheduled task", &e)),
                })
            })
            .await?;
        let _ = stored;
        Ok(self.get_task(task.id).await?.unwrap_or(task))
    }

    async fn get_task(&self, task_id: Uuid) -> LaiResult<Option<ScheduledTask>> {
        let id = task_id.to_string();
        self.db.run(move |conn| task_by_id(conn, &id)).await
    }

    async fn update_task(&self, task: ScheduledTask) -> LaiResult<bool> {
        let t = task;
        let n = self
            .db
            .run(move |conn| {
                transaction(conn, |conn| {
                    update_task_row(conn, &t)
                        .map_err(|e| storage_error("could not update scheduled task", &e))
                })
            })
            .await?;
        Ok(n > 0)
    }

    async fn list_tasks(&self) -> LaiResult<Vec<ScheduledTask>> {
        let rows = self
            .db
            .run(|conn| {
                let mut stmt = conn
                    .prepare_cached(&format!(
                        "SELECT {TASK_COLUMNS} FROM scheduled_tasks ORDER BY created_at, id"
                    ))
                    .db()?;
                let rows = stmt
                    .query_map([], read_task_row)
                    .db()?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .db()?;
                Ok(rows)
            })
            .await?;
        rows.into_iter().map(to_task).collect()
    }

    async fn delete_task(&self, task_id: Uuid) -> LaiResult<bool> {
        let id = task_id.to_string();
        let n = self
            .db
            .run(move |conn| {
                transaction(conn, |conn| {
                    conn.execute_cached("DELETE FROM scheduled_tasks WHERE id = ?", [&id])
                        .db()
                })
            })
            .await?;
        Ok(n > 0)
    }

    async fn claim_slot(
        &self,
        task_id: Uuid,
        scheduled_for: Timestamp,
        max_attempts: i64,
        now: Timestamp,
    ) -> LaiResult<Option<TaskRun>> {
        let task_id = task_id.to_string();
        let slot = iso(&scheduled_for);
        let now_s = iso(&now);
        let new_run = Uuid::new_v4().to_string();
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    let state: Option<(i64, i64, String)> = conn
                        .query_row_cached(
                            "SELECT enabled, paused, status FROM scheduled_tasks WHERE id = ?",
                            [&task_id],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .optional()
                        .db()?;
                    let Some((enabled, paused, status)) = state else {
                        return Ok(None);
                    };
                    if enabled == 0 || paused != 0 || status == "cancelled" {
                        return Ok(None);
                    }
                    // A retry (after a backoff, a restart or sleep/wake) reuses the failed /
                    // interrupted row of this task: the same slot row, attempt + 1.
                    let pending: Option<String> = conn
                        .query_row_cached(
                            "SELECT id FROM scheduled_task_runs WHERE task_id = ? AND \
                             status IN ('failed', 'interrupted') AND attempt < ? \
                             ORDER BY scheduled_for DESC LIMIT 1",
                            params![task_id, max_attempts],
                            |r| r.get(0),
                        )
                        .optional()
                        .db()?;
                    let run = if let Some(pending_id) = pending {
                        let updated = conn
                            .execute_cached(
                                "UPDATE scheduled_task_runs SET status = 'running', \
                                 attempt = attempt + 1, started_at = ?, finished_at = NULL, \
                                 error = NULL WHERE id = ? AND \
                                 status IN ('failed', 'interrupted') AND attempt < ?",
                                params![now_s, pending_id, max_attempts],
                            )
                            .db()?;
                        if updated == 0 {
                            return Ok(None);
                        }
                        match run_by_id_raw(conn, &pending_id)? {
                            Some(run) => run,
                            None => {
                                return Err(LaiError::storage(
                                    "the scheduled run row disappeared while it was retried",
                                ))
                            }
                        }
                    } else {
                        // One slot, one row: a second insert for (task_id, scheduled_for) does nothing.
                        let inserted = conn
                            .execute_cached(
                                "INSERT INTO scheduled_task_runs (id, task_id, scheduled_for, \
                                 attempt, status, started_at, finished_at, error, result_json, \
                                 agent_task_id) VALUES (?, ?, ?, 1, 'running', ?, NULL, NULL, '{}', \
                                 NULL) ON CONFLICT (task_id, scheduled_for) DO NOTHING",
                                params![new_run, task_id, slot, now_s],
                            )
                            .db()?;
                        if inserted == 1 {
                            match run_by_slot_raw(conn, &task_id, &slot)? {
                                Some(run) => run,
                                None => {
                                    return Err(LaiError::storage(
                                        "the scheduled run row disappeared after it was inserted",
                                    ))
                                }
                            }
                        } else {
                            let Some(existing) = run_by_slot_raw(conn, &task_id, &slot)? else {
                                return Ok(None);
                            };
                            let retryable = matches!(
                                existing.status,
                                TaskRunStatus::Failed | TaskRunStatus::Interrupted
                            ) && existing.attempt < max_attempts;
                            if !retryable {
                                return Ok(None);
                            }
                            let updated = conn
                                .execute_cached(
                                    "UPDATE scheduled_task_runs SET status = 'running', \
                                     attempt = attempt + 1, started_at = ?, finished_at = NULL, \
                                     error = NULL WHERE id = ? AND \
                                     status IN ('failed', 'interrupted') AND attempt < ?",
                                    params![now_s, existing.id.to_string(), max_attempts],
                                )
                                .db()?;
                            if updated == 0 {
                                return Ok(None);
                            }
                            match run_by_id_raw(conn, &existing.id.to_string())? {
                                Some(run) => run,
                                None => {
                                    return Err(LaiError::storage(
                                        "the scheduled run row disappeared while it was retried",
                                    ))
                                }
                            }
                        }
                    };
                    conn.execute_cached(
                        "UPDATE scheduled_tasks SET status = 'running', last_run_at = ?, \
                         attempts = ?, next_run_at = NULL, updated_at = ? WHERE id = ?",
                        params![now_s, run.attempt, now_s, task_id],
                    )
                    .db()?;
                    Ok(Some(run))
                })
            })
            .await
    }

    async fn record_skipped(
        &self,
        task_id: Uuid,
        scheduled_for: Timestamp,
        reason: &str,
        now: Timestamp,
    ) -> LaiResult<bool> {
        let task_id = task_id.to_string();
        let slot = iso(&scheduled_for);
        let now_s = iso(&now);
        let reason = reason.to_string();
        let new_run = Uuid::new_v4().to_string();
        let inserted = self
            .db
            .run(move |conn| {
                transaction(conn, |conn| {
                    let n = conn
                        .execute_cached(
                            "INSERT INTO scheduled_task_runs (id, task_id, scheduled_for, attempt, \
                             status, started_at, finished_at, error, result_json, agent_task_id) \
                             VALUES (?, ?, ?, 1, 'skipped', ?, ?, ?, '{}', NULL) \
                             ON CONFLICT (task_id, scheduled_for) DO NOTHING",
                            params![new_run, task_id, slot, now_s, now_s, reason],
                        )
                        .db()?;
                    if n == 1 {
                        conn.execute_cached(
                            "UPDATE scheduled_tasks SET updated_at = ? WHERE id = ?",
                            params![now_s, task_id],
                        )
                        .db()?;
                    }
                    Ok(n == 1)
                })
            })
            .await?;
        Ok(inserted)
    }

    async fn run_for_slot(
        &self,
        task_id: Uuid,
        scheduled_for: Timestamp,
    ) -> LaiResult<Option<TaskRun>> {
        let task_id = task_id.to_string();
        let slot = iso(&scheduled_for);
        self.db
            .run(move |conn| run_by_slot_raw(conn, &task_id, &slot))
            .await
    }

    async fn get_run(&self, run_id: Uuid) -> LaiResult<Option<TaskRun>> {
        let id = run_id.to_string();
        self.db.run(move |conn| run_by_id_raw(conn, &id)).await
    }

    async fn set_run_agent_task(&self, run_id: Uuid, agent_task_id: Uuid) -> LaiResult<()> {
        let id = run_id.to_string();
        let agent = agent_task_id.to_string();
        let updated = self
            .db
            .run(move |conn| {
                transaction(conn, |conn| {
                    conn.execute_cached(
                        "UPDATE scheduled_task_runs SET agent_task_id = ? WHERE id = ?",
                        params![agent, id],
                    )
                    .db()
                })
            })
            .await?;
        if updated == 0 {
            return Err(
                LaiError::not_found("no such scheduled run").detail("run_id", run_id.to_string())
            );
        }
        Ok(())
    }

    async fn finish_run(
        &self,
        run_id: Uuid,
        status: TaskRunStatus,
        now: Timestamp,
        error: Option<String>,
        result: JsonValue,
    ) -> LaiResult<()> {
        let id = run_id.to_string();
        let now_s = iso(&now);
        let result_s = json_col(&result, "run result")?;
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    conn.execute_cached(
                        "UPDATE scheduled_task_runs SET status = ?, finished_at = ?, error = ?, \
                         result_json = ? WHERE id = ?",
                        params![status.as_str(), now_s, error, result_s, id],
                    )
                    .db()
                })
            })
            .await?;
        Ok(())
    }

    async fn recover_running(&self, now: Timestamp) -> LaiResult<Vec<TaskRun>> {
        let now_s = iso(&now);
        let rows = self
            .db
            .run(move |conn| {
                transaction(conn, |conn| {
                    let ids: Vec<String> = {
                        let mut stmt = conn
                            .prepare_cached(
                                "SELECT id FROM scheduled_task_runs WHERE status = 'running' \
                                 ORDER BY started_at, id",
                            )
                            .db()?;
                        let rows = stmt
                            .query_map([], |r| r.get::<_, String>(0))
                            .db()?
                            .collect::<rusqlite::Result<Vec<_>>>()
                            .db()?;
                        rows
                    };
                    conn.execute_cached(
                        "UPDATE scheduled_task_runs SET status = 'interrupted', finished_at = ?, \
                         error = 'interrupted: the core restarted' WHERE status = 'running'",
                        params![now_s],
                    )
                    .db()?;
                    conn.execute_cached(
                        "UPDATE scheduled_tasks SET status = 'interrupted', updated_at = ? \
                         WHERE status = 'running'",
                        params![now_s],
                    )
                    .db()?;
                    let mut out = Vec::with_capacity(ids.len());
                    for id in ids {
                        if let Some(run) = run_by_id_raw(conn, &id)? {
                            out.push(run);
                        }
                    }
                    Ok(out)
                })
            })
            .await?;
        Ok(rows)
    }

    async fn list_runs(&self, task_id: Option<Uuid>, limit: i64) -> LaiResult<Vec<TaskRun>> {
        let limit = limit.clamp(1, 200);
        let filter = task_id.map(|id| id.to_string());
        let rows = self
            .db
            .run(move |conn| match filter {
                Some(id) => {
                    let mut stmt = conn
                        .prepare_cached(&format!(
                            "SELECT {RUN_COLUMNS} FROM scheduled_task_runs WHERE task_id = ? \
                             ORDER BY started_at DESC, scheduled_for DESC, id DESC LIMIT ?"
                        ))
                        .db()?;
                    let rows = stmt
                        .query_map(params![id, limit], read_run_row)
                        .db()?
                        .collect::<rusqlite::Result<Vec<_>>>()
                        .db()?;
                    Ok(rows)
                }
                None => {
                    let mut stmt = conn
                        .prepare_cached(&format!(
                            "SELECT {RUN_COLUMNS} FROM scheduled_task_runs \
                             ORDER BY started_at DESC, scheduled_for DESC, id DESC LIMIT ?"
                        ))
                        .db()?;
                    let rows = stmt
                        .query_map(params![limit], read_run_row)
                        .db()?
                        .collect::<rusqlite::Result<Vec<_>>>()
                        .db()?;
                    Ok(rows)
                }
            })
            .await?;
        rows.into_iter().map(to_run).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations_runner::MigrationRunner;
    use lai_contracts::config::DatabaseConfig;

    async fn db() -> (tempfile::TempDir, Arc<SqliteDatabase>) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(SqliteDatabase::new(
            dir.path().join("t.sqlite3"),
            dir.path().join("b"),
            dir.path().join("q"),
            DatabaseConfig::default(),
        ));
        db.start().await.unwrap();
        (dir, db)
    }

    fn task(trigger: TaskTrigger) -> ScheduledTask {
        let now = Timestamp::now();
        ScheduledTask {
            id: Uuid::new_v4(),
            spec: TaskSpec::new("t", "backup", trigger),
            status: TaskStatus::Scheduled,
            paused: false,
            next_run_at: Some(now.plus_seconds(60.0)),
            last_run_at: None,
            attempts: 0,
            last_error: None,
            run_count: 0,
            created_at: now,
            updated_at: now,
        }
    }

    #[tokio::test]
    async fn slot_claims_are_unique() {
        let (_dir, db) = db().await;
        let store = SqliteSchedulerStore::new(db);
        let t = task(TaskTrigger {
            interval_seconds: Some(60),
            ..TaskTrigger::default()
        });
        let created = store.create_task(t).await.unwrap();
        let slot = created.next_run_at.unwrap();
        let now = Timestamp::now();
        let first = store.claim_slot(created.id, slot, 3, now).await.unwrap();
        assert_eq!(first.as_ref().unwrap().attempt, 1);
        assert_eq!(first.as_ref().unwrap().status, TaskRunStatus::Running);
        // second claim of the same slot does nothing
        assert!(store
            .claim_slot(created.id, slot, 3, now)
            .await
            .unwrap()
            .is_none());
        let runs = store.list_runs(Some(created.id), 10).await.unwrap();
        assert_eq!(runs.len(), 1);
        // the task is running and has no next_run_at while it runs
        let running = store.get_task(created.id).await.unwrap().unwrap();
        assert_eq!(running.status, TaskStatus::Running);
        assert_eq!(running.next_run_at, None);
        assert_eq!(running.attempts, 1);
    }

    #[tokio::test]
    async fn a_failed_slot_is_retried_on_the_same_row_until_max_attempts() {
        let (_dir, db) = db().await;
        let store = SqliteSchedulerStore::new(db);
        let created = store
            .create_task(task(TaskTrigger {
                interval_seconds: Some(60),
                ..TaskTrigger::default()
            }))
            .await
            .unwrap();
        let slot = created.next_run_at.unwrap();
        let run = store
            .claim_slot(created.id, slot, 3, Timestamp::now())
            .await
            .unwrap()
            .unwrap();
        store
            .finish_run(
                run.id,
                TaskRunStatus::Failed,
                Timestamp::now(),
                Some("boom".into()),
                JsonValue::Null,
            )
            .await
            .unwrap();
        let retry = store
            .claim_slot(created.id, slot, 3, Timestamp::now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retry.id, run.id);
        assert_eq!(retry.attempt, 2);
        store
            .finish_run(
                run.id,
                TaskRunStatus::Failed,
                Timestamp::now(),
                Some("boom".into()),
                JsonValue::Null,
            )
            .await
            .unwrap();
        let third = store
            .claim_slot(created.id, slot, 3, Timestamp::now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(third.attempt, 3);
        store
            .finish_run(
                run.id,
                TaskRunStatus::Failed,
                Timestamp::now(),
                Some("boom".into()),
                JsonValue::Null,
            )
            .await
            .unwrap();
        // max attempts reached
        assert!(store
            .claim_slot(created.id, slot, 3, Timestamp::now())
            .await
            .unwrap()
            .is_none());
        let runs = store.list_runs(Some(created.id), 10).await.unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].attempt, 3);
        assert_eq!(runs[0].status, TaskRunStatus::Failed);
    }

    #[tokio::test]
    async fn executed_slots_are_not_retried_and_success_is_final() {
        let (_dir, db) = db().await;
        let store = SqliteSchedulerStore::new(db);
        let created = store
            .create_task(task(TaskTrigger {
                interval_seconds: Some(60),
                ..TaskTrigger::default()
            }))
            .await
            .unwrap();
        let slot = created.next_run_at.unwrap();
        let run = store
            .claim_slot(created.id, slot, 3, Timestamp::now())
            .await
            .unwrap()
            .unwrap();
        store
            .finish_run(
                run.id,
                TaskRunStatus::Succeeded,
                Timestamp::now(),
                None,
                serde_json::json!({"ok": true}),
            )
            .await
            .unwrap();
        assert!(store
            .claim_slot(created.id, slot, 3, Timestamp::now())
            .await
            .unwrap()
            .is_none());
        let runs = store.list_runs(None, 10).await.unwrap();
        assert_eq!(runs[0].status, TaskRunStatus::Succeeded);
        assert_eq!(runs[0].result["ok"], true);
    }

    #[tokio::test]
    async fn recovery_interrupts_running_runs() {
        let (_dir, db) = db().await;
        let store = SqliteSchedulerStore::new(db);
        let created = store
            .create_task(task(TaskTrigger {
                interval_seconds: Some(60),
                ..TaskTrigger::default()
            }))
            .await
            .unwrap();
        let slot = created.next_run_at.unwrap();
        let run = store
            .claim_slot(created.id, slot, 3, Timestamp::now())
            .await
            .unwrap()
            .unwrap();
        let recovered = store.recover_running(Timestamp::now()).await.unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].id, run.id);
        assert_eq!(recovered[0].status, TaskRunStatus::Interrupted);
        let task = store.get_task(created.id).await.unwrap().unwrap();
        assert_eq!(task.status, TaskStatus::Interrupted);
        // the interrupted slot can be retried, never duplicated
        let retried = store
            .claim_slot(created.id, slot, 3, Timestamp::now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retried.id, run.id);
        assert_eq!(retried.attempt, 2);
    }

    #[tokio::test]
    async fn idempotency_key_and_skipped_slots() {
        let (_dir, db) = db().await;
        let store = SqliteSchedulerStore::new(db);
        let mut t = task(TaskTrigger {
            interval_seconds: Some(60),
            ..TaskTrigger::default()
        });
        t.spec.idempotency_key = Some("daily-backup".into());
        let created = store.create_task(t.clone()).await.unwrap();
        let mut dup = t;
        dup.id = Uuid::new_v4();
        let err = store.create_task(dup).await.unwrap_err();
        assert_eq!(err.code, lai_contracts::ErrorCode::Conflict);
        assert_eq!(err.details["task_id"], created.id.to_string());

        let slot = created.next_run_at.unwrap();
        let now = Timestamp::now();
        assert!(store
            .record_skipped(created.id, slot, "battery", now)
            .await
            .unwrap());
        assert!(!store
            .record_skipped(created.id, slot, "battery", now)
            .await
            .unwrap());
        let run = store.claim_slot(created.id, slot, 3, now).await.unwrap();
        assert!(run.is_none());
        let runs = store.list_runs(Some(created.id), 10).await.unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, TaskRunStatus::Skipped);
        assert_eq!(runs[0].error.as_deref(), Some("battery"));
    }

    #[tokio::test]
    async fn run_link_is_persisted_and_requires_an_existing_run() {
        let (_dir, db) = db().await;
        let store = SqliteSchedulerStore::new(db);
        let missing = store
            .set_run_agent_task(Uuid::new_v4(), Uuid::new_v4())
            .await
            .unwrap_err();
        assert_eq!(missing.code, lai_contracts::ErrorCode::NotFound);

        let created = store
            .create_task(task(TaskTrigger {
                interval_seconds: Some(60),
                ..TaskTrigger::default()
            }))
            .await
            .unwrap();
        let slot = created.next_run_at.unwrap();
        let run = store
            .claim_slot(created.id, slot, 3, Timestamp::now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(run.agent_task_id, None);
        let agent_task_id = Uuid::new_v4();
        store
            .set_run_agent_task(run.id, agent_task_id)
            .await
            .unwrap();
        let linked = store.get_run(run.id).await.unwrap().unwrap();
        assert_eq!(linked.agent_task_id, Some(agent_task_id));
    }

    #[tokio::test]
    async fn database_rejects_unknown_kinds_and_mutations_work() {
        let (_dir, db) = db().await;
        let store = SqliteSchedulerStore::new(db.clone());
        let ok = store
            .create_task(task(TaskTrigger {
                interval_seconds: Some(60),
                ..TaskTrigger::default()
            }))
            .await
            .unwrap();
        let mut bad = task(TaskTrigger {
            interval_seconds: Some(60),
            ..TaskTrigger::default()
        });
        bad.spec.kind = "shell".into();
        assert!(store.create_task(bad).await.is_err());

        let mut updated = ok.clone();
        updated.spec.name = "renamed".into();
        updated.status = TaskStatus::Paused;
        updated.paused = true;
        updated.spec.enabled = false;
        updated.updated_at = Timestamp::now().plus_seconds(1.0);
        assert!(store.update_task(updated).await.unwrap());
        let got = store.get_task(ok.id).await.unwrap().unwrap();
        assert_eq!(got.spec.name, "renamed");
        assert_eq!(got.status, TaskStatus::Paused);
        assert!(got.paused && !got.spec.enabled);
        // paused tasks cannot claim
        let slot = ok.next_run_at.unwrap();
        assert!(store
            .claim_slot(ok.id, slot, 3, Timestamp::now())
            .await
            .unwrap()
            .is_none());
        assert!(store.delete_task(ok.id).await.unwrap());
        assert!(store.get_task(ok.id).await.unwrap().is_none());
        let _ = MigrationRunner::bundled();
    }
}
