//! SQLite persistence of context generations, summaries and consolidation runs (migration 0004).

use std::sync::Arc;

use async_trait::async_trait;
use lai_contracts::components::context::{
    ConsolidationRunInfo, ConsolidationStage, ConsolidationTrigger, ContextStore, HandoffRecord,
    LiveItem, RunUpdate, SummaryRecord,
};
use lai_contracts::{JsonMap, JsonValue, LaiError, LaiResult};
use rusqlite::{params, Connection, OptionalExtension, Row};
use uuid::Uuid;

use crate::database::SqliteDatabase;
use crate::pyjson::{dumps, Dumps};
use crate::sql::{
    db_error, is_constraint, now_iso, parse_enum, parse_json, parse_ts, parse_uuid, transaction,
    CachedSql, Params, SqlResultExt,
};

const RUN_COLS: &str =
    "id, session_id, generation, trigger, stage, retire_to_item, tokens_before, tokens_after, \
    state, attempts, error, created_at, updated_at";

#[allow(clippy::type_complexity)]
fn run_row(
    r: &Row<'_>,
) -> rusqlite::Result<(
    String,
    String,
    i64,
    String,
    String,
    i64,
    i64,
    Option<i64>,
    String,
    i64,
    Option<String>,
    String,
    String,
)> {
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
    ))
}

fn query_runs(
    conn: &Connection,
    sql: &str,
    params: &Params,
) -> LaiResult<Vec<ConsolidationRunInfo>> {
    let mut stmt = conn.prepare_cached(sql).db()?;
    let rows = stmt
        .query_map(params.as_params(), run_row)
        .db()?
        .collect::<rusqlite::Result<Vec<_>>>()
        .db()?;
    rows.into_iter()
        .map(|r| {
            Ok(ConsolidationRunInfo {
                id: parse_uuid(&r.0)?,
                session_id: parse_uuid(&r.1)?,
                generation: r.2,
                trigger: parse_enum(&r.3)?,
                stage: parse_enum(&r.4)?,
                retire_to_item: r.5,
                tokens_before: r.6,
                tokens_after: r.7,
                state: match parse_json(&r.8)? {
                    JsonValue::Object(map) => map,
                    _ => JsonMap::new(),
                },
                attempts: r.9,
                error: r.10,
                created_at: parse_ts(&r.11)?,
                updated_at: parse_ts(&r.12)?,
            })
        })
        .collect()
}

fn run_by_id(conn: &Connection, run_id: &str) -> LaiResult<Option<ConsolidationRunInfo>> {
    let mut p = Params::new();
    p.text(run_id);
    Ok(query_runs(
        conn,
        &format!("SELECT {RUN_COLS} FROM consolidation_runs WHERE id = ?"),
        &p,
    )?
    .into_iter()
    .next())
}

fn active_generation(conn: &Connection, session_id: &str) -> LaiResult<i64> {
    let row: Option<i64> = conn
        .query_row_cached(
            "SELECT generation FROM context_generations WHERE session_id = ? AND state = 'active'",
            [session_id],
            |r| r.get(0),
        )
        .optional()
        .db()?;
    if let Some(generation) = row {
        return Ok(generation);
    }
    let last: i64 = conn
        .query_row_cached(
            "SELECT coalesce(max(generation), 0) FROM context_generations WHERE session_id = ?",
            [session_id],
            |r| r.get(0),
        )
        .db()?;
    let generation = last + 1;
    conn.execute_cached(
        "INSERT INTO context_generations (session_id, generation, state, opened_at) VALUES (?, ?, 'active', ?)",
        params![session_id, generation, now_iso()],
    )
    .db()?;
    Ok(generation)
}

/// Summaries become part of the live context only once their generation was closed by a completed run.
const CLOSED: &str =
    "generation IN (SELECT generation FROM context_generations WHERE session_id = ? AND state = 'closed')";

fn summary(r: (i64, String, i64, i64, String)) -> LaiResult<SummaryRecord> {
    Ok(SummaryRecord {
        generation: r.0,
        content: r.1,
        token_count: r.2,
        covers_to_item: r.3,
        created_at: parse_ts(&r.4)?,
    })
}

fn handoff(r: (i64, String, String, String)) -> LaiResult<HandoffRecord> {
    Ok(HandoffRecord {
        generation: r.0,
        content: r.1,
        open_tasks: match parse_json(&r.2)? {
            JsonValue::Array(items) => items,
            _ => Vec::new(),
        },
        created_at: parse_ts(&r.3)?,
    })
}

fn summary_query(
    conn: &Connection,
    sql: &str,
    params: &Params,
) -> LaiResult<Option<SummaryRecord>> {
    conn.query_row_cached(sql, params.as_params(), |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    })
    .optional()
    .db()?
    .map(summary)
    .transpose()
}

fn handoff_query(
    conn: &Connection,
    sql: &str,
    params: &Params,
) -> LaiResult<Option<HandoffRecord>> {
    conn.query_row_cached(sql, params.as_params(), |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })
    .optional()
    .db()?
    .map(handoff)
    .transpose()
}

fn live_items(conn: &Connection, sql: &str, params: &Params) -> LaiResult<Vec<LiveItem>> {
    let mut stmt = conn.prepare_cached(sql).db()?;
    let rows = stmt
        .query_map(params.as_params(), |r| {
            Ok(LiveItem {
                id: r.get(0)?,
                role: r.get(1)?,
                content: r.get(2)?,
                token_count: r.get(3)?,
            })
        })
        .db()?
        .collect::<rusqlite::Result<Vec<_>>>()
        .db()?;
    Ok(rows)
}

fn truncate(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

pub struct SqliteContextStore {
    db: Arc<SqliteDatabase>,
}

impl SqliteContextStore {
    pub fn new(db: Arc<SqliteDatabase>) -> Self {
        Self { db }
    }
}

#[async_trait]
impl ContextStore for SqliteContextStore {
    async fn active_generation(&self, session_id: Uuid) -> LaiResult<i64> {
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    let sid = session_id.to_string();
                    let found = conn
                        .query_row_cached(
                            "SELECT 1 FROM memory_sessions WHERE id = ?",
                            [&sid],
                            |_| Ok(()),
                        )
                        .optional()
                        .db()?;
                    if found.is_none() {
                        return Err(
                            LaiError::not_found("chat session not found").detail("session_id", sid)
                        );
                    }
                    active_generation(conn, &sid)
                })
            })
            .await
    }

    async fn live_items(&self, session_id: Uuid) -> LaiResult<Vec<LiveItem>> {
        self.db
            .run(move |conn| {
                let mut p = Params::new();
                p.text(session_id.to_string());
                live_items(
                    conn,
                    "SELECT id, role, content, token_count FROM memory_items WHERE session_id = ? AND rolled_over = 0 \
                     AND role IN ('user', 'assistant') ORDER BY id",
                    &p,
                )
            })
            .await
    }

    async fn items_through(&self, session_id: Uuid, last_item: i64) -> LaiResult<Vec<LiveItem>> {
        self.db
            .run(move |conn| {
                let mut p = Params::new();
                p.text(session_id.to_string()).int(last_item);
                live_items(
                    conn,
                    "SELECT id, role, content, token_count FROM memory_items WHERE session_id = ? AND rolled_over = 0 \
                     AND id <= ? ORDER BY id",
                    &p,
                )
            })
            .await
    }

    async fn latest_summary(&self, session_id: Uuid) -> LaiResult<Option<SummaryRecord>> {
        self.db
            .run(move |conn| {
                let mut p = Params::new();
                p.text(session_id.to_string()).text(session_id.to_string());
                summary_query(
                    conn,
                    &format!(
                        "SELECT generation, content, token_count, covers_to_item, created_at FROM context_summaries \
                         WHERE session_id = ? AND {CLOSED} ORDER BY generation DESC LIMIT 1"
                    ),
                    &p,
                )
            })
            .await
    }

    async fn latest_handoff(&self, session_id: Uuid) -> LaiResult<Option<HandoffRecord>> {
        self.db
            .run(move |conn| {
                let mut p = Params::new();
                p.text(session_id.to_string()).text(session_id.to_string());
                handoff_query(
                    conn,
                    &format!(
                        "SELECT generation, content, open_tasks, created_at FROM handoff_summaries \
                         WHERE session_id = ? AND {CLOSED} ORDER BY generation DESC LIMIT 1"
                    ),
                    &p,
                )
            })
            .await
    }

    /// The summaries a run committed, whether or not its generation is closed yet.
    async fn run_summaries(
        &self,
        run_id: Uuid,
    ) -> LaiResult<(Option<SummaryRecord>, Option<HandoffRecord>)> {
        self.db
            .run(move |conn| {
                let mut p = Params::new();
                p.text(run_id.to_string());
                let s = summary_query(
                    conn,
                    "SELECT generation, content, token_count, covers_to_item, created_at FROM context_summaries \
                     WHERE run_id = ?",
                    &p,
                )?;
                let h = handoff_query(
                    conn,
                    "SELECT generation, content, open_tasks, created_at FROM handoff_summaries WHERE run_id = ?",
                    &p,
                )?;
                Ok((s, h))
            })
            .await
    }

    async fn open_run(&self, session_id: Uuid) -> LaiResult<Option<ConsolidationRunInfo>> {
        self.db
            .run(move |conn| {
                let mut p = Params::new();
                p.text(session_id.to_string());
                Ok(query_runs(
                    conn,
                    &format!(
                        "SELECT {RUN_COLS} FROM consolidation_runs WHERE session_id = ? \
                         AND stage NOT IN ('completed', 'failed')"
                    ),
                    &p,
                )?
                .into_iter()
                .next())
            })
            .await
    }

    async fn open_runs(&self) -> LaiResult<Vec<ConsolidationRunInfo>> {
        self.db
            .run(|conn| {
                query_runs(
                    conn,
                    &format!(
                        "SELECT {RUN_COLS} FROM consolidation_runs WHERE stage NOT IN ('completed', 'failed') \
                         ORDER BY created_at"
                    ),
                    &Params::new(),
                )
            })
            .await
    }

    async fn run(&self, run_id: Uuid) -> LaiResult<Option<ConsolidationRunInfo>> {
        self.db
            .run(move |conn| run_by_id(conn, &run_id.to_string()))
            .await
    }

    async fn create_run(
        &self,
        session_id: Uuid,
        generation: i64,
        trigger: ConsolidationTrigger,
        retire_to_item: i64,
        tokens_before: i64,
    ) -> LaiResult<ConsolidationRunInfo> {
        let run_id = Uuid::new_v4().to_string();
        self.db
            .run(move |conn| {
                let now = now_iso();
                transaction(conn, |conn| {
                    conn.execute_cached(
                        "INSERT INTO consolidation_runs (id, session_id, generation, trigger, stage, retire_to_item, \
                         tokens_before, created_at, updated_at) VALUES (?, ?, ?, ?, 'started', ?, ?, ?, ?)",
                        params![
                            run_id,
                            session_id.to_string(),
                            generation,
                            trigger.as_str(),
                            retire_to_item,
                            tokens_before,
                            now,
                            now
                        ],
                    )
                    .map_err(|e| {
                        if is_constraint(&e) {
                            LaiError::storage("a consolidation run is already open for this session")
                        } else {
                            db_error(e)
                        }
                    })
                })?;
                run_by_id(conn, &run_id)?
                    .ok_or_else(|| LaiError::internal("created consolidation run vanished"))
            })
            .await
    }

    async fn update_run(&self, run_id: Uuid, update: RunUpdate) -> LaiResult<ConsolidationRunInfo> {
        self.db
            .run(move |conn| {
                let mut sets = vec!["updated_at = ?"];
                let mut p = Params::new();
                p.text(now_iso());
                if let Some(stage) = update.stage {
                    sets.push("stage = ?");
                    p.text(stage.as_str());
                }
                if let Some(state) = update.state {
                    sets.push("state = ?");
                    p.text(dumps(&JsonValue::Object(state), Dumps::UNICODE));
                }
                if let Some(tokens_after) = update.tokens_after {
                    sets.push("tokens_after = ?");
                    p.int(tokens_after);
                }
                if let Some(error) = &update.error {
                    sets.push("error = ?");
                    p.text(truncate(error, 2000));
                }
                if update.attempt {
                    sets.push("attempts = attempts + 1");
                }
                p.text(run_id.to_string());
                transaction(conn, |conn| {
                    conn.execute_cached(
                        &format!(
                            "UPDATE consolidation_runs SET {} WHERE id = ?",
                            sets.join(", ")
                        ),
                        p.as_params(),
                    )
                    .db()
                })?;
                run_by_id(conn, &run_id.to_string())?.ok_or_else(|| {
                    LaiError::not_found("consolidation run not found")
                        .detail("run_id", run_id.to_string())
                })
            })
            .await
    }

    async fn complete_run(&self, run_id: Uuid) -> LaiResult<(i64, i64, i64)> {
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    let row: Option<(String, i64, i64, String)> = conn
                        .query_row_cached(
                            "SELECT session_id, generation, retire_to_item, stage FROM consolidation_runs WHERE id = ?",
                            [run_id.to_string()],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                        )
                        .optional()
                        .db()?;
                    let Some((session_id, generation, retire_to, stage)) = row else {
                        return Err(LaiError::not_found("consolidation run not found")
                            .detail("run_id", run_id.to_string()));
                    };
                    if stage == ConsolidationStage::Completed.as_str() {
                        return Ok((0, generation, generation + 1));
                    }
                    if stage != ConsolidationStage::ContextVerified.as_str() {
                        return Err(LaiError::storage("the replacement context was not verified")
                            .detail("stage", stage));
                    }
                    let retired = conn
                        .execute_cached(
                            "UPDATE memory_items SET rolled_over = 1 WHERE session_id = ? AND id <= ? AND rolled_over = 0",
                            params![session_id, retire_to],
                        )
                        .db()? as i64;
                    let now = now_iso();
                    conn.execute_cached(
                        "UPDATE context_generations SET state = 'closed', closed_at = ?, closed_by_run = ? \
                         WHERE session_id = ? AND generation = ? AND state = 'active'",
                        params![now, run_id.to_string(), session_id, generation],
                    )
                    .db()?;
                    let opened = active_generation(conn, &session_id)?;
                    conn.execute_cached(
                        "UPDATE consolidation_runs SET stage = 'completed', updated_at = ? WHERE id = ?",
                        params![now, run_id.to_string()],
                    )
                    .db()?;
                    Ok((retired, generation, opened))
                })
            })
            .await
    }

    async fn fail_run(&self, run_id: Uuid, error: &str) -> LaiResult<()> {
        let error = truncate(error, 2000);
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    conn.execute_cached(
                        "UPDATE consolidation_runs SET stage = 'failed', error = ?, updated_at = ? WHERE id = ? \
                         AND stage <> 'completed'",
                        params![error, now_iso(), run_id.to_string()],
                    )
                    .db()?;
                    Ok(())
                })
            })
            .await
    }
}
