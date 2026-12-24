//! SQLite persistence of agent tasks and their write-ahead step log (migration 0004).

use std::sync::Arc;

use async_trait::async_trait;
use lai_contracts::components::agent_core::{
    AgentPhase, AgentStepRecord, AgentStore, AgentTaskDetail, AgentTaskRecord, AgentTaskStatus,
    StatusChange, StepStatus,
};
use lai_contracts::{JsonValue, LaiError, LaiResult};
use rusqlite::{params, Connection, OptionalExtension, Row};
use uuid::Uuid;

use crate::database::SqliteDatabase;
use crate::pyjson::{dumps, Dumps};
use crate::sql::{
    marks, now_iso, parse_enum, parse_json, parse_ts, parse_ts_opt, parse_uuid, parse_uuid_opt,
    transaction, CachedSql, Params, SqlResultExt,
};

const TASK_COLS: &str =
    "id, session_id, goal, status, allowed_tools, max_steps, step_count, tool_calls, tainted, \
    answer, error_code, error, requested_by, resume_count, created_at, updated_at, finished_at, \
    scheduler_run_id, local_only";
const TERMINAL: [&str; 3] = ["cancelled", "succeeded", "failed"];

struct TaskRow {
    id: String,
    session_id: Option<String>,
    goal: String,
    status: String,
    allowed_tools: String,
    max_steps: i64,
    step_count: i64,
    tool_calls: i64,
    tainted: i64,
    answer: Option<String>,
    error_code: Option<String>,
    error: Option<String>,
    requested_by: String,
    resume_count: i64,
    created_at: String,
    updated_at: String,
    finished_at: Option<String>,
    scheduler_run_id: Option<String>,
    local_only: bool,
}

fn task_row(r: &Row<'_>) -> rusqlite::Result<TaskRow> {
    Ok(TaskRow {
        id: r.get(0)?,
        session_id: r.get(1)?,
        goal: r.get(2)?,
        status: r.get(3)?,
        allowed_tools: r.get(4)?,
        max_steps: r.get(5)?,
        step_count: r.get(6)?,
        tool_calls: r.get(7)?,
        tainted: r.get(8)?,
        answer: r.get(9)?,
        error_code: r.get(10)?,
        error: r.get(11)?,
        requested_by: r.get(12)?,
        resume_count: r.get(13)?,
        created_at: r.get(14)?,
        updated_at: r.get(15)?,
        finished_at: r.get(16)?,
        scheduler_run_id: r.get(17)?,
        local_only: r.get(18)?,
    })
}

fn task(row: TaskRow) -> LaiResult<AgentTaskRecord> {
    let allowed_tools: Vec<String> = serde_json::from_value(parse_json(&row.allowed_tools)?)
        .map_err(|e| LaiError::internal(format!("bad stored allowed_tools: {e}")))?;
    Ok(AgentTaskRecord {
        id: parse_uuid(&row.id)?,
        session_id: parse_uuid_opt(row.session_id)?,
        goal: row.goal,
        status: parse_enum(&row.status)?,
        allowed_tools,
        max_steps: row.max_steps,
        step_count: row.step_count,
        tool_calls: row.tool_calls,
        tainted: row.tainted != 0,
        answer: row.answer,
        error_code: row.error_code,
        error: row.error,
        requested_by: row.requested_by,
        resume_count: row.resume_count,
        created_at: parse_ts(&row.created_at)?,
        updated_at: parse_ts(&row.updated_at)?,
        finished_at: parse_ts_opt(row.finished_at)?,
        scheduler_run_id: parse_uuid_opt(row.scheduler_run_id)?,
        local_only: row.local_only,
    })
}

fn find(conn: &Connection, task_id: Uuid) -> LaiResult<Option<AgentTaskRecord>> {
    conn.query_row_cached(
        &format!("SELECT {TASK_COLS} FROM agent_tasks WHERE id = ?"),
        [task_id.to_string()],
        task_row,
    )
    .optional()
    .db()?
    .map(task)
    .transpose()
}

fn get(conn: &Connection, task_id: Uuid) -> LaiResult<AgentTaskRecord> {
    find(conn, task_id)?.ok_or_else(|| {
        LaiError::not_found("agent task not found").detail("task_id", task_id.to_string())
    })
}

fn json_opt(value: &JsonValue) -> Option<String> {
    if value.is_null() {
        None
    } else {
        Some(dumps(value, Dumps::UNICODE))
    }
}

pub struct SqliteAgentStore {
    db: Arc<SqliteDatabase>,
}

impl SqliteAgentStore {
    pub fn new(db: Arc<SqliteDatabase>) -> Self {
        Self { db }
    }
}

#[async_trait]
impl AgentStore for SqliteAgentStore {
    async fn create(
        &self,
        session_id: Option<Uuid>,
        goal: String,
        allowed_tools: Vec<String>,
        max_steps: i64,
        requested_by: String,
        scheduler_run_id: Option<Uuid>,
    ) -> LaiResult<AgentTaskRecord> {
        let task_id = Uuid::new_v4();
        let tools = dumps(
            &JsonValue::Array(allowed_tools.into_iter().map(JsonValue::String).collect()),
            Dumps::DEFAULT,
        );
        let run = scheduler_run_id.map(|u| u.to_string());
        self.db
            .run(move |conn| {
                let now = now_iso();
                transaction(conn, |conn| {
                    conn.execute_cached(
                        "INSERT INTO agent_tasks (id, session_id, goal, status, allowed_tools, max_steps, requested_by, \
                         created_at, updated_at, scheduler_run_id) VALUES (?, ?, ?, 'queued', ?, ?, ?, ?, ?, ?)",
                        params![
                            task_id.to_string(),
                            session_id.map(|u| u.to_string()),
                            goal,
                            tools,
                            max_steps,
                            requested_by,
                            now,
                            now,
                            run
                        ],
                    )
                    .db()
                })?;
                get(conn, task_id)
            })
            .await
    }

    async fn get(&self, task_id: Uuid) -> LaiResult<Option<AgentTaskRecord>> {
        self.db.run(move |conn| find(conn, task_id)).await
    }

    async fn find_by_scheduler_run(&self, scheduler_run_id: Uuid) -> LaiResult<Option<Uuid>> {
        let run = scheduler_run_id.to_string();
        let found: Option<String> = self
            .db
            .run(move |conn| {
                conn.query_row_cached(
                    "SELECT id FROM agent_tasks WHERE scheduler_run_id = ?",
                    [run],
                    |r| r.get(0),
                )
                .optional()
                .db()
            })
            .await?;
        found.map(|id| parse_uuid(&id)).transpose()
    }

    async fn detail(&self, task_id: Uuid) -> LaiResult<Option<AgentTaskDetail>> {
        self.db
            .run(move |conn| {
                let Some(record) = find(conn, task_id)? else {
                    return Ok(None);
                };
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT seq, phase, status, tool, arguments, output, error_code, started_at, finished_at \
                         FROM agent_steps WHERE task_id = ? ORDER BY seq",
                    )
                    .db()?;
                let rows = stmt
                    .query_map([task_id.to_string()], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, Option<String>>(5)?,
                            r.get::<_, Option<String>>(6)?,
                            r.get::<_, String>(7)?,
                            r.get::<_, Option<String>>(8)?,
                        ))
                    })
                    .db()?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .db()?;
                let steps = rows
                    .into_iter()
                    .map(|r| {
                        Ok(AgentStepRecord {
                            task_id,
                            seq: r.0,
                            phase: parse_enum(&r.1)?,
                            status: parse_enum(&r.2)?,
                            tool: r.3,
                            arguments: r.4.as_deref().map(parse_json).transpose()?.unwrap_or(JsonValue::Null),
                            output: r.5.as_deref().map(parse_json).transpose()?.unwrap_or(JsonValue::Null),
                            error_code: r.6,
                            started_at: parse_ts(&r.7)?,
                            finished_at: parse_ts_opt(r.8)?,
                        })
                    })
                    .collect::<LaiResult<Vec<_>>>()?;
                Ok(Some(AgentTaskDetail {
                    task: record,
                    steps,
                }))
            })
            .await
    }

    async fn list(
        &self,
        statuses: Option<Vec<AgentTaskStatus>>,
        limit: i64,
    ) -> LaiResult<Vec<AgentTaskRecord>> {
        self.db
            .run(move |conn| {
                let mut sql = format!("SELECT {TASK_COLS} FROM agent_tasks");
                let mut p = Params::new();
                if let Some(statuses) = statuses.filter(|s| !s.is_empty()) {
                    sql.push_str(&format!(" WHERE status IN ({})", marks(statuses.len())));
                    for s in statuses {
                        p.text(s.as_str());
                    }
                }
                sql.push_str(" ORDER BY updated_at DESC LIMIT ?");
                p.int(limit);
                let mut stmt = conn.prepare_cached(&sql).db()?;
                let rows = stmt
                    .query_map(p.as_params(), task_row)
                    .db()?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .db()?;
                rows.into_iter().map(task).collect()
            })
            .await
    }

    async fn set_status(
        &self,
        task_id: Uuid,
        status: AgentTaskStatus,
        change: StatusChange,
    ) -> LaiResult<AgentTaskRecord> {
        self.db
            .run(move |conn| {
                let now = now_iso();
                transaction(conn, |conn| {
                    let row: Option<String> = conn
                        .query_row_cached(
                            "SELECT status FROM agent_tasks WHERE id = ?",
                            [task_id.to_string()],
                            |r| r.get(0),
                        )
                        .optional()
                        .db()?;
                    // A terminal status is final: a late cleanup or post-success step must not
                    // overwrite an outcome that is already settled.
                    if let Some(current) = row {
                        if !TERMINAL.contains(&current.as_str()) {
                            let error = change.error.as_deref().filter(|e| !e.is_empty()).map(|e| {
                                e.chars().take(2000).collect::<String>()
                            });
                            conn.execute_cached(
                                "UPDATE agent_tasks SET status = ?, answer = coalesce(?, answer), error_code = ?, error = ?, \
                                 resume_count = resume_count + ?, updated_at = ?, \
                                 finished_at = CASE WHEN ? IN ('cancelled', 'succeeded', 'failed') THEN ? ELSE NULL END \
                                 WHERE id = ?",
                                params![
                                    status.as_str(),
                                    change.answer,
                                    change.error_code,
                                    error,
                                    if change.resumed { 1 } else { 0 },
                                    now,
                                    status.as_str(),
                                    now,
                                    task_id.to_string()
                                ],
                            )
                            .db()?;
                        }
                    }
                    Ok(())
                })?;
                get(conn, task_id)
            })
            .await
    }

    async fn mark_tainted(&self, task_id: Uuid) -> LaiResult<()> {
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    conn.execute_cached(
                        "UPDATE agent_tasks SET tainted = 1, updated_at = ? WHERE id = ?",
                        params![now_iso(), task_id.to_string()],
                    )
                    .db()?;
                    Ok(())
                })
            })
            .await
    }

    async fn mark_local_only(&self, task_id: Uuid) -> LaiResult<()> {
        // Migration 0011's triggers carry the mark to the task's conversation and memories.
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    conn.execute_cached(
                        "UPDATE agent_tasks SET local_only = 1 WHERE id = ? AND local_only = 0",
                        [task_id.to_string()],
                    )
                    .db()?;
                    if get(conn, task_id)?.local_only {
                        Ok(())
                    } else {
                        Err(LaiError::internal("the local-only mark was not stored"))
                    }
                })
            })
            .await
    }

    async fn begin_step(
        &self,
        task_id: Uuid,
        phase: AgentPhase,
        tool: Option<String>,
        arguments: JsonValue,
    ) -> LaiResult<i64> {
        self.db
            .run(move |conn| {
                let now = now_iso();
                transaction(conn, |conn| {
                    let seq: i64 = conn
                        .query_row_cached(
                            "SELECT coalesce(max(seq), 0) + 1 FROM agent_steps WHERE task_id = ?",
                            [task_id.to_string()],
                            |r| r.get(0),
                        )
                        .db()?;
                    conn.execute_cached(
                        "INSERT INTO agent_steps (task_id, seq, phase, status, tool, arguments, started_at) \
                         VALUES (?, ?, ?, 'started', ?, ?, ?)",
                        params![
                            task_id.to_string(),
                            seq,
                            phase.as_str(),
                            tool,
                            json_opt(&arguments),
                            now
                        ],
                    )
                    .db()?;
                    let counter = match phase {
                        AgentPhase::Plan => Some("step_count"),
                        AgentPhase::Execute => Some("tool_calls"),
                        _ => None,
                    };
                    if let Some(counter) = counter {
                        conn.execute_cached(
                            &format!(
                                "UPDATE agent_tasks SET {counter} = {counter} + 1, updated_at = ? WHERE id = ?"
                            ),
                            params![now, task_id.to_string()],
                        )
                        .db()?;
                    }
                    Ok(seq)
                })
            })
            .await
    }

    async fn finish_step(
        &self,
        task_id: Uuid,
        seq: i64,
        status: StepStatus,
        output: JsonValue,
        error_code: Option<String>,
    ) -> LaiResult<()> {
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    conn.execute_cached(
                        "UPDATE agent_steps SET status = ?, output = ?, error_code = ?, finished_at = ? \
                         WHERE task_id = ? AND seq = ?",
                        params![
                            status.as_str(),
                            json_opt(&output),
                            error_code,
                            now_iso(),
                            task_id.to_string(),
                            seq
                        ],
                    )
                    .db()?;
                    Ok(())
                })
            })
            .await
    }

    async fn recover(&self) -> LaiResult<(i64, i64)> {
        self.db
            .run(|conn| {
                let now = now_iso();
                transaction(conn, |conn| {
                    let steps = conn
                        .execute_cached(
                            "UPDATE agent_steps SET status = 'unknown_outcome', finished_at = ?, error_code = 'INTERRUPTED' \
                             WHERE status = 'started'",
                            [&now],
                        )
                        .db()? as i64;
                    let tasks = conn
                        .execute_cached(
                            "UPDATE agent_tasks SET status = 'interrupted', updated_at = ? \
                             WHERE status IN ('queued', 'running', 'waiting_approval')",
                            [&now],
                        )
                        .db()? as i64;
                    Ok((tasks, steps))
                })
            })
            .await
    }
}
