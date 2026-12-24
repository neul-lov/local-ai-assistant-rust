//! SQLite outbox of UI notifications (table `ui_notifications`, migration 0005).

use std::sync::Arc;

use async_trait::async_trait;
use chrono::Duration;
use lai_contracts::components::native_ui::{
    NewUINotification, NotificationOutbox, UIPushNotification,
};
use lai_contracts::{LaiResult, Timestamp};
use rusqlite::{params, OptionalExtension, Row};
use uuid::Uuid;

use crate::database::SqliteDatabase;
use crate::sql::{
    iso, parse_enum, parse_ts, parse_uuid, parse_uuid_opt, transaction, CachedSql, SqlResultExt,
};

const COLUMNS: &str =
    "seq, uid, kind, level, title, body, approval_id, task_id, confirm, created_at, expires_at";

/// Acknowledged or expired notifications are kept this long (for diagnostics), then removed.
fn keep_done() -> Duration {
    Duration::days(1)
}

type RawRow = (
    i64,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    i64,
    String,
    String,
);

fn raw(r: &Row<'_>) -> rusqlite::Result<RawRow> {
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
    ))
}

fn notification(r: RawRow) -> LaiResult<UIPushNotification> {
    Ok(UIPushNotification {
        seq: r.0,
        id: parse_uuid(&r.1)?,
        kind: parse_enum(&r.2)?,
        level: parse_enum(&r.3)?,
        title: r.4,
        body: r.5,
        approval_id: parse_uuid_opt(r.6)?,
        task_id: parse_uuid_opt(r.7)?,
        confirm: r.8 != 0,
        created_at: parse_ts(&r.9)?,
        expires_at: parse_ts(&r.10)?,
        show_system_notification: false,
    })
}

pub struct SqliteNotificationOutbox {
    db: Arc<SqliteDatabase>,
}

impl SqliteNotificationOutbox {
    pub fn new(db: Arc<SqliteDatabase>) -> Self {
        Self { db }
    }
}

#[async_trait]
impl NotificationOutbox for SqliteNotificationOutbox {
    async fn add(
        &self,
        notification_in: NewUINotification,
        now: Timestamp,
        ttl_seconds: i64,
    ) -> LaiResult<UIPushNotification> {
        let uid = Uuid::new_v4().to_string();
        let expires = Timestamp::from(now.inner() + Duration::seconds(ttl_seconds));
        let n = notification_in;
        let row = self
            .db
            .run(move |conn| {
                transaction(conn, |conn| {
                    conn.execute_cached(
                        "INSERT INTO ui_notifications (uid, kind, level, title, body, approval_id, task_id, confirm, \
                         created_at, expires_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                        params![
                            uid,
                            n.kind.as_str(),
                            n.level.as_str(),
                            n.title,
                            n.body,
                            n.approval_id.map(|u| u.to_string()),
                            n.task_id.map(|u| u.to_string()),
                            n.confirm as i64,
                            iso(&now),
                            iso(&expires)
                        ],
                    )
                    .db()?;
                    conn.query_row_cached(
                        &format!("SELECT {COLUMNS} FROM ui_notifications WHERE uid = ?"),
                        [&uid],
                        raw,
                    )
                    .db()
                })
            })
            .await?;
        notification(row)
    }

    async fn pending(
        &self,
        after_seq: i64,
        now: Timestamp,
        limit: i64,
    ) -> LaiResult<Vec<UIPushNotification>> {
        let rows = self
            .db
            .run(move |conn| {
                let mut stmt = conn
                    .prepare_cached(&format!(
                        "SELECT {COLUMNS} FROM ui_notifications WHERE acked_at IS NULL AND seq > ? AND expires_at > ? \
                         ORDER BY seq LIMIT ?"
                    ))
                    .db()?;
                let rows = stmt
                    .query_map(params![after_seq, iso(&now), limit], raw)
                    .db()?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .db()?;
                Ok(rows)
            })
            .await?;
        rows.into_iter().map(notification).collect()
    }

    async fn mark_delivered(&self, seqs: Vec<i64>, now: Timestamp) -> LaiResult<()> {
        if seqs.is_empty() {
            return Ok(());
        }
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    let mut stmt = conn
                        .prepare_cached(
                            "UPDATE ui_notifications SET attempts = attempts + 1, \
                             delivered_at = COALESCE(delivered_at, ?) WHERE seq = ?",
                        )
                        .db()?;
                    let ts = iso(&now);
                    for seq in seqs {
                        stmt.execute(params![ts, seq]).db()?;
                    }
                    Ok(())
                })
            })
            .await
    }

    async fn ack(&self, seqs: Vec<i64>, now: Timestamp) -> LaiResult<i64> {
        if seqs.is_empty() {
            return Ok(0);
        }
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    let ts = iso(&now);
                    let mut total = 0i64;
                    for seq in seqs {
                        total += conn
                            .execute_cached(
                                "UPDATE ui_notifications SET acked_at = ? WHERE seq = ? AND acked_at IS NULL",
                                params![ts, seq],
                            )
                            .db()? as i64;
                    }
                    Ok(total)
                })
            })
            .await
    }

    async fn ack_for_approval(&self, approval_id: Uuid, now: Timestamp) -> LaiResult<Vec<i64>> {
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    let seqs = {
                        let mut stmt = conn
                            .prepare_cached(
                                "SELECT seq FROM ui_notifications WHERE approval_id = ? AND kind = 'approval_required' \
                                 AND acked_at IS NULL",
                            )
                            .db()?;
                        let rows = stmt
                            .query_map([approval_id.to_string()], |r| r.get::<_, i64>(0))
                            .db()?
                            .collect::<rusqlite::Result<Vec<_>>>()
                            .db()?;
                        rows
                    };
                    let ts = iso(&now);
                    for seq in &seqs {
                        conn.execute_cached(
                            "UPDATE ui_notifications SET acked_at = ? WHERE seq = ?",
                            params![ts, seq],
                        )
                        .db()?;
                    }
                    Ok(seqs)
                })
            })
            .await
    }

    async fn purge(&self, now: Timestamp) -> LaiResult<i64> {
        let cutoff = iso(&Timestamp::from(now.inner() - keep_done()));
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    Ok(conn
                        .execute_cached(
                            "DELETE FROM ui_notifications WHERE (acked_at IS NOT NULL AND acked_at < ?) OR expires_at < ?",
                            params![cutoff, cutoff],
                        )
                        .db()? as i64)
                })
            })
            .await
    }

    async fn last_seq(&self) -> LaiResult<i64> {
        self.db
            .run(|conn| {
                Ok(conn
                    .query_row_cached(
                        "SELECT seq FROM sqlite_sequence WHERE name = 'ui_notifications'",
                        [],
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()
                    .db()?
                    .unwrap_or(0))
            })
            .await
    }
}
