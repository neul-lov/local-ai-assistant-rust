//! Website sign-ins (migration 0010). No password or cookie is ever written here.

use std::sync::Arc;

use async_trait::async_trait;
use lai_contracts::components::logins::{SiteLogin, SiteLoginStore};
use lai_contracts::LaiResult;
use rusqlite::params;
use uuid::Uuid;

use crate::database::SqliteDatabase;
use crate::sql::{
    iso, iso_opt, parse_ts, parse_ts_opt, parse_uuid, transaction, CachedSql, SqlResultExt,
};

const COLUMNS: &str = "id, name, login_url, origin, username, has_password, agent_access, \
                       signed_in_at, last_used_at, created_at";

struct Row {
    id: String,
    login: (String, String, String, String, bool, bool),
    signed_in_at: Option<String>,
    last_used_at: Option<String>,
    created_at: String,
}

fn read_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        id: r.get(0)?,
        login: (
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?,
            r.get(6)?,
        ),
        signed_in_at: r.get(7)?,
        last_used_at: r.get(8)?,
        created_at: r.get(9)?,
    })
}

fn to_login(row: Row) -> LaiResult<SiteLogin> {
    let (name, login_url, origin, username, has_password, agent_access) = row.login;
    Ok(SiteLogin {
        id: parse_uuid(&row.id)?,
        name,
        login_url,
        origin,
        username,
        has_password,
        agent_access,
        signed_in_at: parse_ts_opt(row.signed_in_at)?,
        last_used_at: parse_ts_opt(row.last_used_at)?,
        created_at: parse_ts(&row.created_at)?,
    })
}

pub struct SqliteSiteLoginStore {
    db: Arc<SqliteDatabase>,
}

impl SqliteSiteLoginStore {
    pub fn new(db: Arc<SqliteDatabase>) -> Self {
        Self { db }
    }

    async fn query(&self, clause: &'static str, args: Vec<String>) -> LaiResult<Vec<SiteLogin>> {
        let rows = self
            .db
            .run(move |conn| {
                let mut stmt = conn
                    .prepare_cached(&format!("SELECT {COLUMNS} FROM site_logins {clause}"))
                    .db()?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(args.iter()), read_row)
                    .db()?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .db()?;
                Ok(rows)
            })
            .await?;
        rows.into_iter().map(to_login).collect()
    }
}

#[async_trait]
impl SiteLoginStore for SqliteSiteLoginStore {
    async fn list(&self) -> LaiResult<Vec<SiteLogin>> {
        self.query("ORDER BY created_at, name", vec![]).await
    }

    async fn get(&self, id: Uuid) -> LaiResult<Option<SiteLogin>> {
        Ok(self
            .query("WHERE id = ?", vec![id.to_string()])
            .await?
            .into_iter()
            .next())
    }

    async fn insert(&self, login: &SiteLogin) -> LaiResult<()> {
        let l = login.clone();
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    conn.execute_cached(
                        &format!(
                            "INSERT INTO site_logins ({COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
                        ),
                        params![
                            l.id.to_string(),
                            l.name,
                            l.login_url,
                            l.origin,
                            l.username,
                            l.has_password,
                            l.agent_access,
                            iso_opt(l.signed_in_at.as_ref()),
                            iso_opt(l.last_used_at.as_ref()),
                            iso(&l.created_at),
                        ],
                    )
                    .db()?;
                    Ok(())
                })
            })
            .await
    }

    async fn update(&self, login: &SiteLogin) -> LaiResult<bool> {
        let l = login.clone();
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    let changed = conn
                        .execute_cached(
                            "UPDATE site_logins SET name = ?, login_url = ?, origin = ?, username = ?, \
                             has_password = ?, agent_access = ?, signed_in_at = ?, last_used_at = ? \
                             WHERE id = ?",
                            params![
                                l.name,
                                l.login_url,
                                l.origin,
                                l.username,
                                l.has_password,
                                l.agent_access,
                                iso_opt(l.signed_in_at.as_ref()),
                                iso_opt(l.last_used_at.as_ref()),
                                l.id.to_string(),
                            ],
                        )
                        .db()?;
                    Ok(changed > 0)
                })
            })
            .await
    }

    async fn delete(&self, id: Uuid) -> LaiResult<bool> {
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    let n = conn
                        .execute_cached(
                            "DELETE FROM site_logins WHERE id = ?",
                            params![id.to_string()],
                        )
                        .db()?;
                    Ok(n > 0)
                })
            })
            .await
    }
}
