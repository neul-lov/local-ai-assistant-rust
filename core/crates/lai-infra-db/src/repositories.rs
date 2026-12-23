//! SQLite-backed implementations of the audit and settings contracts.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use lai_contracts::audit::{AuditEvent, AuditReader, AuditRecord, AuditSink};
use lai_contracts::settings::{
    looks_like_secret_key, setting_adapter, setting_definition, setting_definitions,
};
use lai_contracts::storage::SettingsStore;
use lai_contracts::{JsonMap, JsonValue, LaiError, LaiResult};
use rusqlite::params;

use crate::database::SqliteDatabase;
use crate::pyjson::{dumps, Dumps};
use crate::redact::redact_map;
use crate::sql::{
    iso, now_iso, parse_enum, parse_json, parse_ts, parse_uuid_opt, storage_error, transaction,
    CachedSql, SqlResultExt,
};

/// Append-only audit log (`AuditSink` + `AuditReader`). Secret-like keys are redacted.
pub struct SqliteAuditLog {
    db: Arc<SqliteDatabase>,
}

impl SqliteAuditLog {
    pub fn new(db: Arc<SqliteDatabase>) -> Self {
        Self { db }
    }
}

#[async_trait]
impl AuditSink for SqliteAuditLog {
    async fn record(&self, event: AuditEvent) -> LaiResult<()> {
        event.validate().map_err(LaiError::validation)?;
        let details = dumps(
            &JsonValue::Object(redact_map(&event.details)),
            Dumps::UNICODE_SORTED,
        );
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    conn.execute_cached(
                        "INSERT INTO audit_log (occurred_at, event_type, actor, outcome, request_id, \
                         session_id, details_json) VALUES (?, ?, ?, ?, ?, ?, ?)",
                        params![
                            iso(&event.occurred_at),
                            event.event_type,
                            event.actor,
                            event.outcome.as_str(),
                            event.request_id.map(|u| u.to_string()),
                            event.session_id.map(|u| u.to_string()),
                            details,
                        ],
                    )
                    .map_err(|e| storage_error("could not write audit event", &e))?;
                    Ok(())
                })
            })
            .await
    }
}

#[async_trait]
impl AuditReader for SqliteAuditLog {
    async fn recent(&self, limit: i64, event_type: Option<String>) -> LaiResult<Vec<AuditRecord>> {
        if !(1..=10_000).contains(&limit) {
            return Err(LaiError::validation("limit must be between 1 and 10000"));
        }
        let rows = self
            .db
            .run(move |conn| {
                let mut sql = String::from(
                    "SELECT id, occurred_at, event_type, actor, outcome, request_id, session_id, \
                     details_json FROM audit_log",
                );
                let mut values: Vec<rusqlite::types::Value> = Vec::new();
                if let Some(t) = event_type {
                    sql.push_str(" WHERE event_type = ?");
                    values.push(t.into());
                }
                sql.push_str(" ORDER BY id DESC LIMIT ?");
                values.push(limit.into());
                let mut stmt = conn.prepare_cached(&sql).db()?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(values.iter()), |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, Option<String>>(5)?,
                            r.get::<_, Option<String>>(6)?,
                            r.get::<_, String>(7)?,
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
                |(id, at, event_type, actor, outcome, request, session, details)| {
                    let details = match parse_json(&details)? {
                        JsonValue::Object(map) => map,
                        _ => JsonMap::new(),
                    };
                    Ok(AuditRecord {
                        id,
                        occurred_at: parse_ts(&at)?,
                        event_type,
                        actor,
                        outcome: parse_enum(&outcome)?,
                        request_id: parse_uuid_opt(request)?,
                        session_id: parse_uuid_opt(session)?,
                        details,
                    })
                },
            )
            .collect()
    }
}

/// `SettingsStore` over the `settings` table, validated against the key registry.
pub struct SqliteSettingsStore {
    db: Arc<SqliteDatabase>,
}

impl SqliteSettingsStore {
    pub fn new(db: Arc<SqliteDatabase>) -> Self {
        Self { db }
    }

    fn validate(key: &str, value: &JsonValue) -> LaiResult<JsonValue> {
        if looks_like_secret_key(key) {
            return Err(LaiError::permission_denied(
                "secrets must not be stored in the settings database",
            )
            .detail("key", key));
        }
        let Some(adapter) = setting_adapter(key) else {
            return Err(LaiError::not_found("unknown setting key").detail("key", key));
        };
        adapter.validate(value, true).map_err(|errors| {
            LaiError::storage("invalid value for setting")
                .detail("key", key)
                .detail("errors", errors)
        })
    }
}

#[async_trait]
impl SettingsStore for SqliteSettingsStore {
    async fn get(&self, key: &str) -> LaiResult<JsonValue> {
        let Some(definition) = setting_definition(key) else {
            return Err(LaiError::not_found("unknown setting key").detail("key", key));
        };
        let owned = key.to_string();
        let stored = self
            .db
            .run(move |conn| {
                match conn.query_row_cached(
                    "SELECT value_json FROM settings WHERE key = ?",
                    [owned],
                    |r| r.get::<_, String>(0),
                ) {
                    Ok(v) => Ok(Some(v)),
                    Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                    Err(e) => Err(crate::sql::db_error(e)),
                }
            })
            .await?;
        match stored {
            None => Ok(definition.default.clone()),
            Some(text) => Self::validate(key, &parse_json(&text)?),
        }
    }

    async fn set(&self, key: &str, value: JsonValue, actor: &str) -> LaiResult<()> {
        let validated = Self::validate(key, &value)?;
        let payload = dumps(&validated, Dumps::DEFAULT);
        let key = key.to_string();
        let actor = actor.to_string();
        self.db
            .run(move |conn| {
                transaction(conn, |conn| {
                    conn.execute_cached(
                        "INSERT INTO settings (key, value_json, updated_at, updated_by) VALUES (?, ?, ?, ?) \
                         ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json, \
                         updated_at = excluded.updated_at, updated_by = excluded.updated_by",
                        params![key, payload, now_iso(), actor],
                    )
                    .db()?;
                    Ok(())
                })
            })
            .await
    }

    async fn all(&self) -> LaiResult<JsonMap> {
        let rows = self
            .db
            .run(|conn| {
                let mut stmt = conn
                    .prepare_cached("SELECT key, value_json FROM settings")
                    .db()?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .db()?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .db()?;
                Ok(rows)
            })
            .await?;
        let mut stored: HashMap<String, JsonValue> = HashMap::new();
        for (key, text) in rows {
            stored.insert(key, parse_json(&text)?);
        }
        let mut values = JsonMap::new();
        for definition in setting_definitions() {
            let mut value = stored
                .get(&definition.key)
                .cloned()
                .unwrap_or_else(|| definition.default.clone());
            if let (Some(adapter), true) = (
                setting_adapter(&definition.key),
                stored.contains_key(&definition.key),
            ) {
                // A value stored by an older version that the current rules no longer allow
                // (e.g. a context budget above 100 000) falls back to the default.
                if adapter.validate(&value, false).is_err() {
                    value = definition.default.clone();
                }
            }
            values.insert(definition.key.clone(), value);
        }
        Ok(values)
    }
}
