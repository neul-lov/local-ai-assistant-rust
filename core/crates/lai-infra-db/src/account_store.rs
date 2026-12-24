//! Linked accounts (Phase 6). No token is ever written here (see migration 0006).

use std::sync::Arc;

use async_trait::async_trait;
use lai_contracts::components::accounts::{
    AccountProvider, AccountRecord, AccountStore, KEYCHAIN_SERVICE_PREFIX,
};
use lai_contracts::{LaiError, LaiResult};
use rusqlite::params;
use uuid::Uuid;

use crate::database::SqliteDatabase;
use crate::sql::{
    iso, iso_opt, parse_enum, parse_ts, parse_ts_opt, parse_uuid, storage_error, transaction,
    CachedSql, SqlResultExt,
};

const COLUMNS: &str = "id, provider, email, display_name, scopes_json, keychain_service, status, \
                       linked_at, last_refreshed_at, last_error";

type Row = (
    String,
    String,
    String,
    Option<String>,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
);

fn read_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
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

fn to_record(row: Row) -> LaiResult<AccountRecord> {
    let (id, provider, email, display_name, scopes, service, status, linked, refreshed, error) =
        row;
    Ok(AccountRecord {
        id: parse_uuid(&id)?,
        provider: parse_enum(&provider)?,
        email,
        display_name,
        scopes: serde_json::from_str(&scopes)
            .map_err(|e| LaiError::storage("bad scopes column").detail("error", e.to_string()))?,
        keychain_service: service,
        status: parse_enum(&status)?,
        linked_at: parse_ts(&linked)?,
        last_refreshed_at: parse_ts_opt(refreshed)?,
        last_error: error,
    })
}

pub struct SqliteAccountStore {
    db: Arc<SqliteDatabase>,
}

impl SqliteAccountStore {
    pub fn new(db: Arc<SqliteDatabase>) -> Self {
        Self { db }
    }

    async fn query(
        &self,
        clause: &'static str,
        args: Vec<String>,
    ) -> LaiResult<Vec<AccountRecord>> {
        let rows = self
            .db
            .run(move |conn| {
                let mut stmt = conn
                    .prepare_cached(&format!("SELECT {COLUMNS} FROM accounts {clause}"))
                    .db()?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(args.iter()), read_row)
                    .db()?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .db()?;
                Ok(rows)
            })
            .await?;
        rows.into_iter().map(to_record).collect()
    }
}

#[async_trait]
impl AccountStore for SqliteAccountStore {
    async fn list(&self) -> LaiResult<Vec<AccountRecord>> {
        self.query("ORDER BY linked_at, email", vec![]).await
    }

    async fn get(&self, id: Uuid) -> LaiResult<Option<AccountRecord>> {
        Ok(self
            .query("WHERE id = ?", vec![id.to_string()])
            .await?
            .into_iter()
            .next())
    }

    async fn find_by_email(
        &self,
        provider: AccountProvider,
        email: &str,
    ) -> LaiResult<Option<AccountRecord>> {
        Ok(self
            .query(
                "WHERE provider = ? AND lower(email) = lower(?)",
                vec![provider.as_str().to_string(), email.to_string()],
            )
            .await?
            .into_iter()
            .next())
    }

    async fn upsert(&self, record: &AccountRecord) -> LaiResult<()> {
        if !record.keychain_service.starts_with(KEYCHAIN_SERVICE_PREFIX) {
            return Err(LaiError::validation(
                "keychain service outside the accounts prefix",
            ));
        }
        let r = record.clone();
        let scopes = serde_json::to_string(&r.scopes)
            .map_err(|e| LaiError::internal("bad scopes").detail("error", e.to_string()))?;
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    conn.execute_cached(
                        "INSERT INTO accounts (id, provider, email, display_name, scopes_json, \
                         keychain_service, status, linked_at, last_refreshed_at, last_error) \
                         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                         ON CONFLICT(id) DO UPDATE SET email = excluded.email, \
                         display_name = excluded.display_name, scopes_json = excluded.scopes_json, \
                         status = excluded.status, last_refreshed_at = excluded.last_refreshed_at, \
                         last_error = excluded.last_error",
                        params![
                            r.id.to_string(),
                            r.provider.as_str(),
                            r.email,
                            r.display_name,
                            scopes,
                            r.keychain_service,
                            r.status.as_str(),
                            iso(&r.linked_at),
                            iso_opt(r.last_refreshed_at.as_ref()),
                            r.last_error,
                        ],
                    )
                    .map_err(|e| storage_error("could not store account", &e))?;
                    Ok(())
                })
            })
            .await
    }

    async fn update(&self, record: &AccountRecord) -> LaiResult<bool> {
        if !record.keychain_service.starts_with(KEYCHAIN_SERVICE_PREFIX) {
            return Err(LaiError::validation(
                "keychain service outside the accounts prefix",
            ));
        }
        let r = record.clone();
        let scopes = serde_json::to_string(&r.scopes)
            .map_err(|e| LaiError::internal("bad scopes").detail("error", e.to_string()))?;
        let n = self
            .db
            .run(move |conn| {
                transaction(conn, |conn| {
                    conn.execute_cached(
                        "UPDATE accounts SET email = ?, display_name = ?, scopes_json = ?, \
                         status = ?, last_refreshed_at = ?, last_error = ? WHERE id = ?",
                        params![
                            r.email,
                            r.display_name,
                            scopes,
                            r.status.as_str(),
                            iso_opt(r.last_refreshed_at.as_ref()),
                            r.last_error,
                            r.id.to_string(),
                        ],
                    )
                    .map_err(|e| storage_error("could not update account", &e))
                })
            })
            .await?;
        Ok(n > 0)
    }

    async fn delete(&self, id: Uuid) -> LaiResult<bool> {
        let n = self
            .db
            .run(move |conn| {
                transaction(conn, |conn| {
                    conn.execute_cached("DELETE FROM accounts WHERE id = ?", [id.to_string()])
                        .db()
                })
            })
            .await?;
        Ok(n > 0)
    }
}
