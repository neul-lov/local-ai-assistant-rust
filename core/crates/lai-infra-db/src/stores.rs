//! SQLite stores for Phase 2: persistent permission grants and chat history.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use lai_contracts::chat::{ChatRecord, ChatRole, ChatSessionInfo, ChatStore, MemoryStats};
use lai_contracts::components::memory::{ArchiveKind, NewArchiveEvent, Trust};
use lai_contracts::components::permissions::{GrantScope, PermissionGrant, PermissionGrantStore};
use lai_contracts::{LaiError, LaiResult, Timestamp};
use rusqlite::{params, Connection, OptionalExtension};
use uuid::Uuid;

use crate::database::SqliteDatabase;
use crate::memory_store::archive_in;
use crate::sql::{
    iso, iso_opt, parse_enum, parse_ts, parse_ts_opt, parse_uuid, storage_error, transaction,
    SqlResultExt,
};

/// Persistent grants only (scope `persistent`).
pub struct SqlitePermissionGrantStore {
    db: Arc<SqliteDatabase>,
}

impl SqlitePermissionGrantStore {
    pub fn new(db: Arc<SqliteDatabase>) -> Self {
        Self { db }
    }
}

#[async_trait]
impl PermissionGrantStore for SqlitePermissionGrantStore {
    async fn add(&self, grant: PermissionGrant) -> LaiResult<()> {
        if grant.scope != GrantScope::Persistent {
            return Err(LaiError::validation("only persistent grants are stored"));
        }
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    conn.execute(
                        "INSERT INTO permission_grants (id, capability, resource, requester, granted_at, \
                         expires_at) VALUES (?, ?, ?, ?, ?, ?)",
                        params![
                            grant.id.to_string(),
                            grant.capability.as_str(),
                            grant.resource,
                            grant.requester,
                            iso(&grant.granted_at),
                            iso_opt(grant.expires_at.as_ref()),
                        ],
                    )
                    .map_err(|e| storage_error("could not store grant", &e))?;
                    Ok(())
                })
            })
            .await
    }

    async fn remove(&self, grant_id: Uuid) -> LaiResult<bool> {
        let n = self
            .db
            .run(move |conn| {
                transaction(conn, |conn| {
                    conn.execute(
                        "DELETE FROM permission_grants WHERE id = ?",
                        [grant_id.to_string()],
                    )
                    .db()
                })
            })
            .await?;
        Ok(n > 0)
    }

    async fn list(&self) -> LaiResult<Vec<PermissionGrant>> {
        let rows = self
            .db
            .run(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, capability, resource, requester, granted_at, expires_at \
                         FROM permission_grants ORDER BY granted_at",
                    )
                    .db()?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, Option<String>>(5)?,
                        ))
                    })
                    .db()?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .db()?;
                Ok(rows)
            })
            .await?;
        rows.into_iter()
            .map(
                |(id, capability, resource, requester, granted_at, expires_at)| {
                    Ok(PermissionGrant {
                        id: parse_uuid(&id)?,
                        capability: parse_enum(&capability)?,
                        scope: GrantScope::Persistent,
                        resource,
                        requester,
                        granted_at: parse_ts(&granted_at)?,
                        expires_at: parse_ts_opt(expires_at)?,
                    })
                },
            )
            .collect()
    }
}

/// Chat history in `memory_sessions` / `memory_items` (FTS kept in sync by triggers).
pub struct SqliteChatStore {
    db: Arc<SqliteDatabase>,
}

fn session_row(conn: &Connection, session_id: &str) -> LaiResult<Option<ChatSessionInfo>> {
    let row = conn
        .query_row(
            "SELECT s.id, s.title, s.created_at, s.updated_at, \
             (SELECT count(*) FROM memory_items i WHERE i.session_id = s.id), s.local_only \
             FROM memory_sessions s WHERE s.id = ?",
            [session_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, bool>(5)?,
                ))
            },
        )
        .optional()
        .db()?;
    row.map(|(id, title, created_at, updated_at, count, local_only)| {
        Ok(ChatSessionInfo {
            id: parse_uuid(&id)?,
            title,
            created_at: parse_ts(&created_at)?,
            updated_at: parse_ts(&updated_at)?,
            message_count: count,
            local_only,
        })
    })
    .transpose()
}

fn session_ids(conn: &Connection, sql: &str, limit: Option<i64>) -> LaiResult<Vec<String>> {
    let mut stmt = conn.prepare(sql).db()?;
    let params: Vec<i64> = limit.into_iter().collect();
    let rows = stmt
        .query_map(rusqlite::params_from_iter(params), |r| {
            r.get::<_, String>(0)
        })
        .db()?
        .collect::<rusqlite::Result<Vec<_>>>()
        .db()?;
    Ok(rows)
}

impl SqliteChatStore {
    pub fn new(db: Arc<SqliteDatabase>) -> Self {
        Self { db }
    }
}

#[async_trait]
impl ChatStore for SqliteChatStore {
    async fn create_session(&self, title: Option<String>) -> LaiResult<ChatSessionInfo> {
        let session_id = Uuid::new_v4().to_string();
        let now = iso(&Timestamp::now());
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    conn.execute(
                        "INSERT INTO memory_sessions (id, title, created_at, updated_at) VALUES (?, ?, ?, ?)",
                        params![session_id, title, now, now],
                    )
                    .db()
                })?;
                session_row(conn, &session_id)?
                    .ok_or_else(|| LaiError::internal("created chat session vanished"))
            })
            .await
    }

    async fn session(&self, session_id: Uuid) -> LaiResult<Option<ChatSessionInfo>> {
        self.db
            .run(move |conn| session_row(conn, &session_id.to_string()))
            .await
    }

    async fn mark_local_only(&self, session_id: Uuid) -> LaiResult<()> {
        // Migration 0011's triggers carry the mark to the memories taken from the conversation.
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    let id = session_id.to_string();
                    conn.execute(
                        "UPDATE memory_sessions SET local_only = 1 WHERE id = ? AND local_only = 0",
                        [&id],
                    )
                    .db()?;
                    let marked: Option<bool> = conn
                        .query_row(
                            "SELECT local_only FROM memory_sessions WHERE id = ?",
                            [&id],
                            |r| r.get(0),
                        )
                        .optional()
                        .db()?;
                    match marked {
                        Some(true) => Ok(()),
                        Some(false) => {
                            Err(LaiError::internal("the local-only mark was not stored"))
                        }
                        None => {
                            Err(LaiError::not_found("chat session not found")
                                .detail("session_id", id))
                        }
                    }
                })
            })
            .await
    }

    async fn set_auto_title(&self, session_id: Uuid, title: String) -> LaiResult<bool> {
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    // `updated_at` stays: a title is not a new message.
                    let n = conn
                        .execute(
                            "UPDATE memory_sessions SET title = ? WHERE id = ? AND title IS NULL",
                            params![title, session_id.to_string()],
                        )
                        .db()?;
                    Ok(n > 0)
                })
            })
            .await
    }

    async fn latest_session(&self) -> LaiResult<Option<ChatSessionInfo>> {
        self.db
            .run(|conn| {
                let ids = session_ids(
                    conn,
                    "SELECT id FROM memory_sessions ORDER BY updated_at DESC LIMIT 1",
                    None,
                )?;
                match ids.first() {
                    Some(id) => session_row(conn, id),
                    None => Ok(None),
                }
            })
            .await
    }

    async fn append(
        &self,
        session_id: Uuid,
        role: ChatRole,
        content: String,
        token_count: i64,
    ) -> LaiResult<ChatRecord> {
        let now_ts = Timestamp::now();
        let now = iso(&now_ts);
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    let updated = conn
                        .execute(
                            "UPDATE memory_sessions SET updated_at = ? WHERE id = ?",
                            params![now, session_id.to_string()],
                        )
                        .db()?;
                    if updated == 0 {
                        return Err(LaiError::not_found("chat session not found")
                            .detail("session_id", session_id.to_string()));
                    }
                    conn.execute(
                        "INSERT INTO memory_items (session_id, role, content, token_count, created_at) \
                         VALUES (?, ?, ?, ?, ?)",
                        params![session_id.to_string(), role.as_str(), content, token_count, now],
                    )
                    .db()?;
                    let row_id = conn.last_insert_rowid();
                    // The immutable raw archive receives the same message in the same transaction.
                    let mut event = NewArchiveEvent::new(
                        format!("item:{row_id}"),
                        ArchiveKind::Message,
                        if role == ChatRole::User {
                            Trust::User
                        } else {
                            Trust::Model
                        },
                        content.clone(),
                    );
                    event.session_id = Some(session_id);
                    event.role = Some(role.as_str().to_string());
                    event.token_count = Some(token_count);
                    archive_in(conn, vec![event])?;
                    Ok(ChatRecord {
                        id: row_id,
                        session_id,
                        role,
                        content,
                        created_at: parse_ts(&now)?,
                        token_count,
                    })
                })
            })
            .await
    }

    /// The transcript (retired messages included: consolidation never hides what the user sees),
    /// or with `live_only` just the messages still in the active context.
    async fn history(
        &self,
        session_id: Uuid,
        limit: i64,
        live_only: bool,
    ) -> LaiResult<Vec<ChatRecord>> {
        let live = if live_only {
            "AND rolled_over = 0 "
        } else {
            ""
        };
        let rows = self
            .db
            .run(move |conn| {
                let mut stmt = conn
                    .prepare(&format!(
                        "SELECT id, role, content, created_at, token_count FROM memory_items \
                         WHERE session_id = ? {live}AND role IN ('user', 'assistant') \
                         ORDER BY id DESC LIMIT ?"
                    ))
                    .db()?;
                let rows = stmt
                    .query_map(params![session_id.to_string(), limit], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, i64>(4)?,
                        ))
                    })
                    .db()?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .db()?;
                Ok(rows)
            })
            .await?;
        rows.into_iter()
            .rev()
            .map(|(id, role, content, created_at, token_count)| {
                Ok(ChatRecord {
                    id,
                    session_id,
                    role: if role == "user" {
                        ChatRole::User
                    } else {
                        ChatRole::Assistant
                    },
                    content,
                    created_at: parse_ts(&created_at)?,
                    token_count,
                })
            })
            .collect()
    }

    async fn stats(&self) -> LaiResult<MemoryStats> {
        let path = self.db.path().to_path_buf();
        self.db
            .run(move |conn| {
                let sessions: i64 = conn
                    .query_row("SELECT count(*) FROM memory_sessions", [], |r| r.get(0))
                    .db()?;
                let (messages, oldest): (i64, Option<String>) = conn
                    .query_row(
                        "SELECT count(*), min(created_at) FROM memory_items",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .db()?;
                let wal = path.with_file_name(format!(
                    "{}-wal",
                    path.file_name().unwrap_or_default().to_string_lossy()
                ));
                let size: u64 = [path.as_path(), wal.as_path()]
                    .iter()
                    .filter_map(|p| std::fs::metadata(p).ok())
                    .map(|m| m.len())
                    .sum();
                Ok(MemoryStats {
                    sessions,
                    messages,
                    database_bytes: size as i64,
                    oldest_message_at: match oldest {
                        Some(t) if !t.is_empty() => Some(parse_ts(&t)?),
                        _ => None,
                    },
                })
            })
            .await
    }

    /// Record measured token counts of messages (the transcript row only; the archive is immutable).
    async fn set_token_counts(&self, counts: HashMap<i64, i64>) -> LaiResult<()> {
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    let mut stmt = conn
                        .prepare("UPDATE memory_items SET token_count = ? WHERE id = ?")
                        .db()?;
                    for (id, n) in &counts {
                        stmt.execute(params![n, id]).db()?;
                    }
                    Ok(())
                })
            })
            .await
    }

    /// Mark live messages up to `up_to_item` as rolled over (they stay in the archive).
    async fn retire(&self, session_id: Uuid, up_to_item: i64) -> LaiResult<i64> {
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    conn.execute(
                        "UPDATE memory_items SET rolled_over = 1 WHERE session_id = ? AND id <= ? AND rolled_over = 0",
                        params![session_id.to_string(), up_to_item],
                    )
                    .db()
                    .map(|n| n as i64)
                })
            })
            .await
    }

    async fn sessions(&self, limit: i64) -> LaiResult<Vec<ChatSessionInfo>> {
        self.db
            .run(move |conn| {
                let ids = session_ids(
                    conn,
                    "SELECT id FROM memory_sessions ORDER BY updated_at DESC LIMIT ?",
                    Some(limit),
                )?;
                let mut out = Vec::new();
                for id in ids {
                    if let Some(info) = session_row(conn, &id)? {
                        out.push(info);
                    }
                }
                Ok(out)
            })
            .await
    }

    async fn has_activity(&self, session_id: Uuid) -> LaiResult<bool> {
        self.db
            .run(move |conn| {
                conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM memory_items WHERE session_id = ?1) \
                     OR EXISTS (SELECT 1 FROM archive_events WHERE session_id = ?1) \
                     OR EXISTS (SELECT 1 FROM agent_tasks WHERE session_id = ?1) \
                     OR EXISTS (SELECT 1 FROM memories WHERE session_id = ?1) \
                     OR EXISTS (SELECT 1 FROM context_summaries WHERE session_id = ?1) \
                     OR EXISTS (SELECT 1 FROM handoff_summaries WHERE session_id = ?1)",
                    [session_id.to_string()],
                    |r| r.get::<_, bool>(0),
                )
                .db()
            })
            .await
    }

    async fn rename_session(
        &self,
        session_id: Uuid,
        title: Option<String>,
    ) -> LaiResult<Option<ChatSessionInfo>> {
        self.db
            .run(move |conn| {
                let changed = transaction(conn, |conn| {
                    conn.execute(
                        "UPDATE memory_sessions SET title = ? WHERE id = ?",
                        params![title, session_id.to_string()],
                    )
                    .db()
                })?;
                if changed > 0 {
                    session_row(conn, &session_id.to_string())
                } else {
                    Ok(None)
                }
            })
            .await
    }
}
