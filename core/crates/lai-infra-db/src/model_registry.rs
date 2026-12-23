//! `model_registry` table: model paths the user registered outside the managed folders.
//!
//! There is no contracts trait for this registry; the model infrastructure wraps these inherent
//! methods.

use std::sync::Arc;

use lai_contracts::components::model_runtime::ModelFormat;
use lai_contracts::{LaiError, LaiResult};
use rusqlite::params;

use crate::database::SqliteDatabase;
use crate::sql::{db_error, is_constraint, now_iso, storage_error, transaction, CachedSql};

pub struct SqliteModelRegistry {
    db: Arc<SqliteDatabase>,
}

impl SqliteModelRegistry {
    pub fn new(db: Arc<SqliteDatabase>) -> Self {
        Self { db }
    }

    /// Register a model path. An existing `model_id` is left alone; a path registered under another
    /// id is a conflict.
    pub async fn add(
        &self,
        model_id: &str,
        path: &str,
        fmt: ModelFormat,
        actor: &str,
    ) -> LaiResult<()> {
        let (model_id, path_owned, actor) =
            (model_id.to_string(), path.to_string(), actor.to_string());
        let path_detail = path.to_string();
        let result = self
            .db
            .run_raw(move |conn| {
                conn.execute_batch("BEGIN IMMEDIATE")?;
                let r = conn.execute_cached(
                    "INSERT INTO model_registry (id, path, format, registered_at, registered_by) \
                     VALUES (?, ?, ?, ?, ?) ON CONFLICT (id) DO NOTHING",
                    params![model_id, path_owned, fmt.as_str(), now_iso(), actor],
                );
                match r {
                    Ok(_) => match conn.execute_batch("COMMIT") {
                        Ok(()) => Ok(()),
                        Err(e) => {
                            if !conn.is_autocommit() {
                                let _ = conn.execute_batch("ROLLBACK");
                            }
                            Err(e)
                        }
                    },
                    Err(e) => {
                        if !conn.is_autocommit() {
                            let _ = conn.execute_batch("ROLLBACK");
                        }
                        Err(e)
                    }
                }
            })
            .await?;
        match result {
            Ok(()) => Ok(()),
            Err(e) if is_constraint(&e) => {
                Err(LaiError::conflict("path is already registered").detail("path", path_detail))
            }
            Err(e) => Err(storage_error("could not register model", &e)),
        }
    }

    /// Remove a registration; `true` when a row was removed.
    pub async fn remove(&self, model_id: &str) -> LaiResult<bool> {
        let model_id = model_id.to_string();
        let removed = self
            .db
            .run(move |conn| {
                transaction(conn, |conn| {
                    conn.execute_cached("DELETE FROM model_registry WHERE id = ?", [&model_id])
                        .map_err(db_error)
                })
            })
            .await?;
        Ok(removed > 0)
    }

    /// Registered paths, oldest registration first.
    pub async fn paths(&self) -> LaiResult<Vec<String>> {
        self.db
            .run(|conn| {
                let mut stmt = conn
                    .prepare_cached("SELECT path FROM model_registry ORDER BY registered_at")
                    .map_err(db_error)?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(db_error)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(db_error)?;
                Ok(rows)
            })
            .await
    }
}
