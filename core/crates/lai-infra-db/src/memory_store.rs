//! SQLite store of the raw archive, long-term memories and erasure (migration 0004).
//!
//! Only the Memory Manager (application layer) uses this store. Policy decisions — what is a
//! duplicate, a conflict, who may write what — are made by the manager *inside* a transaction
//! through the [`MemoryTx`] port implemented here.

use std::any::Any;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use indexmap::IndexMap;
use lai_contracts::components::memory::{
    best_first, dot_f32_le, ArchiveEvent, ArchiveKind, ConsolidationSummaries, ErasureReport,
    ErasureTarget, LinkRelation, MemoryChanges, MemoryDetail, MemoryInsert, MemoryKind, MemoryLink,
    MemoryQuery, MemoryRecord, MemorySource, MemoryStatus, MemoryStore, MemoryTx, MemoryVersion,
    NewArchiveEvent, ResolvedSource, StoredFtsHit, TxFn,
};
use lai_contracts::text_search::{index_text, match_expression, MatchMode, DEFAULT_MAX_WORDS};
use lai_contracts::{JsonMap, JsonValue, LaiError, LaiResult, Timestamp};
use rusqlite::types::Value;
use rusqlite::{params, Connection, OptionalExtension, Row};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use lai_contracts::components::embeddings::{
    content_sha256, EmbeddingCoverage, EmbeddingIndexStore, EmbeddingReindexJob, EmbeddingWork,
    ReindexJobStatus,
};

use crate::database::SqliteDatabase;
use crate::pyjson::{dumps, Dumps};
use crate::sql::{
    iso, iso_opt, marks, parse_enum, parse_json, parse_ts, parse_ts_opt, parse_uuid,
    parse_uuid_opt, transaction, CachedSql, Params, SqlResultExt,
};

fn sha(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

const EVENT_COLS: &str =
    "id, event_uid, session_id, task_id, kind, role, trust, content, metadata, \
                          token_count, content_sha256, created_at";

/// A raw `archive_events` row.
struct EventRow {
    id: i64,
    event_uid: String,
    session_id: Option<String>,
    task_id: Option<String>,
    kind: String,
    role: Option<String>,
    trust: String,
    content: String,
    metadata: String,
    token_count: Option<i64>,
    content_sha256: String,
    created_at: String,
}

fn event_row(r: &Row<'_>) -> rusqlite::Result<EventRow> {
    Ok(EventRow {
        id: r.get(0)?,
        event_uid: r.get(1)?,
        session_id: r.get(2)?,
        task_id: r.get(3)?,
        kind: r.get(4)?,
        role: r.get(5)?,
        trust: r.get(6)?,
        content: r.get(7)?,
        metadata: r.get(8)?,
        token_count: r.get(9)?,
        content_sha256: r.get(10)?,
        created_at: r.get(11)?,
    })
}

fn event(row: EventRow) -> LaiResult<ArchiveEvent> {
    Ok(ArchiveEvent {
        id: row.id,
        event_uid: row.event_uid,
        session_id: parse_uuid_opt(row.session_id)?,
        task_id: parse_uuid_opt(row.task_id)?,
        kind: parse_enum(&row.kind)?,
        role: row.role,
        trust: parse_enum(&row.trust)?,
        content: row.content,
        metadata: match parse_json(&row.metadata)? {
            JsonValue::Object(map) => map,
            _ => JsonMap::new(),
        },
        token_count: row.token_count,
        content_sha256: row.content_sha256,
        created_at: parse_ts(&row.created_at)?,
    })
}

fn query_events(conn: &Connection, sql: &str, params: &Params) -> LaiResult<Vec<ArchiveEvent>> {
    let mut stmt = conn.prepare_cached(sql).db()?;
    let rows = stmt
        .query_map(params.as_params(), event_row)
        .db()?
        .collect::<rusqlite::Result<Vec<_>>>()
        .db()?;
    rows.into_iter().map(event).collect()
}

const MEMORY_COLS: &str =
    "m.id, m.uid, m.kind, m.subject, m.predicate, m.object, m.content, m.status, \
    m.verification, m.sensitivity, m.confidence, m.importance, m.version, m.session_id, m.task_id, \
    (SELECT s.uid FROM memories s WHERE s.id = m.superseded_by), m.created_by, m.created_at, \
    m.updated_at, m.valid_until, m.last_accessed_at, m.access_count, m.local_only";

struct MemoryRow {
    id: i64,
    uid: String,
    kind: String,
    subject: String,
    predicate: Option<String>,
    object: Option<String>,
    content: String,
    status: String,
    verification: String,
    sensitivity: String,
    confidence: f64,
    importance: f64,
    version: i64,
    session_id: Option<String>,
    task_id: Option<String>,
    superseded_by: Option<String>,
    created_by: String,
    created_at: String,
    updated_at: String,
    valid_until: Option<String>,
    last_accessed_at: Option<String>,
    access_count: i64,
    local_only: bool,
}

fn memory_row(r: &Row<'_>) -> rusqlite::Result<MemoryRow> {
    Ok(MemoryRow {
        id: r.get(0)?,
        uid: r.get(1)?,
        kind: r.get(2)?,
        subject: r.get(3)?,
        predicate: r.get(4)?,
        object: r.get(5)?,
        content: r.get(6)?,
        status: r.get(7)?,
        verification: r.get(8)?,
        sensitivity: r.get(9)?,
        confidence: r.get(10)?,
        importance: r.get(11)?,
        version: r.get(12)?,
        session_id: r.get(13)?,
        task_id: r.get(14)?,
        superseded_by: r.get(15)?,
        created_by: r.get(16)?,
        created_at: r.get(17)?,
        updated_at: r.get(18)?,
        valid_until: r.get(19)?,
        last_accessed_at: r.get(20)?,
        access_count: r.get(21)?,
        local_only: r.get(22)?,
    })
}

/// The indexed text of a memory: subject, predicate, object, content and tags.
fn record_search_text(record: &MemoryRecord) -> String {
    let tags = record.tags.join(" ");
    let parts = [
        record.subject.as_str(),
        record.predicate.as_deref().unwrap_or(""),
        record.object.as_deref().unwrap_or(""),
        record.content.as_str(),
        tags.as_str(),
    ];
    let joined: Vec<&str> = parts.into_iter().filter(|p| !p.is_empty()).collect();
    index_text(&joined.join(" "))
}

/// Order-preserving de-duplication (`dict.fromkeys`).
fn unique<T: Clone + Eq + std::hash::Hash>(values: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut seen = HashSet::new();
    values
        .into_iter()
        .filter(|v| seen.insert(v.clone()))
        .collect()
}

fn ids_query(conn: &Connection, sql: &str, params: &Params) -> LaiResult<Vec<i64>> {
    let mut stmt = conn.prepare_cached(sql).db()?;
    let rows = stmt
        .query_map(params.as_params(), |r| r.get::<_, i64>(0))
        .db()?
        .collect::<rusqlite::Result<Vec<_>>>()
        .db()?;
    Ok(rows)
}

fn strings_query(conn: &Connection, sql: &str, params: &Params) -> LaiResult<Vec<String>> {
    let mut stmt = conn.prepare_cached(sql).db()?;
    let rows = stmt
        .query_map(params.as_params(), |r| r.get::<_, String>(0))
        .db()?
        .collect::<rusqlite::Result<Vec<_>>>()
        .db()?;
    Ok(rows)
}

fn exists(conn: &Connection, sql: &str, value: i64) -> LaiResult<bool> {
    conn.query_row_cached(sql, [value], |_| Ok(()))
        .optional()
        .db()
        .map(|r| r.is_some())
}

fn in_params(values: &[i64]) -> Params {
    let mut p = Params::new();
    for v in values {
        p.int(*v);
    }
    p
}

/// [`MemoryTx`] over one connection inside an open transaction.
pub struct Tx<'c> {
    pub conn: &'c Connection,
    now: Timestamp,
}

impl<'c> Tx<'c> {
    pub fn new(conn: &'c Connection) -> Self {
        Self {
            conn,
            now: Timestamp::now(),
        }
    }

    fn row_id(&self, uid: Uuid) -> LaiResult<Option<i64>> {
        self.conn
            .query_row_cached(
                "SELECT id FROM memories WHERE uid = ?",
                [uid.to_string()],
                |r| r.get(0),
            )
            .optional()
            .db()
    }

    fn id_of(&self, uid: Uuid) -> LaiResult<i64> {
        self.row_id(uid)?
            .ok_or_else(|| LaiError::not_found("memory not found").detail("uid", uid.to_string()))
    }

    /// Full records of the memories with these row ids, in the given order (missing ids skipped).
    pub fn records(&self, ids: &[i64]) -> LaiResult<Vec<MemoryRecord>> {
        let id_list = unique(ids.iter().copied());
        if id_list.is_empty() {
            return Ok(Vec::new());
        }
        let m = marks(id_list.len());
        let params = in_params(&id_list);
        let rows: Vec<MemoryRow> = {
            let mut stmt = self
                .conn
                .prepare_cached(&format!(
                    "SELECT {MEMORY_COLS} FROM memories m WHERE m.id IN ({m})"
                ))
                .db()?;
            let rows = stmt
                .query_map(params.as_params(), memory_row)
                .db()?
                .collect::<rusqlite::Result<Vec<_>>>()
                .db()?;
            rows
        };
        let mut tags: HashMap<i64, Vec<String>> = HashMap::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(&format!(
                    "SELECT memory_id, tag FROM memory_tags WHERE memory_id IN ({m}) ORDER BY tag"
                ))
                .db()?;
            let rows = stmt
                .query_map(params.as_params(), |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                })
                .db()?
                .collect::<rusqlite::Result<Vec<_>>>()
                .db()?;
            for (mid, tag) in rows {
                tags.entry(mid).or_default().push(tag);
            }
        }
        let mut sources: HashMap<i64, Vec<MemorySource>> = HashMap::new();
        {
            let mut stmt = self
                .conn
                .prepare_cached(&format!(
                    "SELECT s.memory_id, s.archive_event_id, (SELECT uid FROM memories x WHERE x.id = s.source_memory_id), \
                     s.excerpt, s.trust, s.added_by, s.added_at FROM memory_sources s WHERE s.memory_id IN ({m}) \
                     ORDER BY s.id"
                ))
                .db()?;
            let rows = stmt
                .query_map(params.as_params(), |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<i64>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                    ))
                })
                .db()?
                .collect::<rusqlite::Result<Vec<_>>>()
                .db()?;
            for (mid, event_id, src_uid, excerpt, trust, added_by, added_at) in rows {
                sources.entry(mid).or_default().push(MemorySource {
                    archive_event_id: event_id,
                    memory_uid: parse_uuid_opt(src_uid)?,
                    excerpt,
                    trust: parse_enum(&trust)?,
                    added_by,
                    added_at: parse_ts(&added_at)?,
                });
            }
        }
        let mut by_id: HashMap<i64, MemoryRow> = rows.into_iter().map(|r| (r.id, r)).collect();
        let mut out = Vec::with_capacity(id_list.len());
        for mid in id_list {
            let Some(r) = by_id.remove(&mid) else {
                continue;
            };
            out.push(MemoryRecord {
                uid: parse_uuid(&r.uid)?,
                kind: parse_enum(&r.kind)?,
                subject: r.subject,
                predicate: r.predicate,
                object: r.object,
                content: r.content,
                status: parse_enum(&r.status)?,
                verification: parse_enum(&r.verification)?,
                sensitivity: parse_enum(&r.sensitivity)?,
                confidence: r.confidence,
                importance: r.importance,
                version: r.version,
                tags: tags.remove(&mid).unwrap_or_default(),
                session_id: parse_uuid_opt(r.session_id)?,
                task_id: parse_uuid_opt(r.task_id)?,
                superseded_by: parse_uuid_opt(r.superseded_by)?,
                created_by: r.created_by,
                created_at: parse_ts(&r.created_at)?,
                updated_at: parse_ts(&r.updated_at)?,
                valid_until: parse_ts_opt(r.valid_until)?,
                last_accessed_at: parse_ts_opt(r.last_accessed_at)?,
                access_count: r.access_count,
                sources: sources.remove(&mid).unwrap_or_default(),
                local_only: r.local_only,
            });
        }
        Ok(out)
    }

    fn one_record(&self, memory_id: i64) -> LaiResult<MemoryRecord> {
        self.records(&[memory_id])?
            .into_iter()
            .next()
            .ok_or_else(|| LaiError::internal("memory row vanished"))
    }

    fn reindex(&self, memory_id: i64, record: &MemoryRecord) -> LaiResult<()> {
        self.conn
            .execute_cached("DELETE FROM memories_fts WHERE rowid = ?", [memory_id])
            .db()?;
        self.conn
            .execute_cached(
                "INSERT INTO memories_fts (rowid, search_text) VALUES (?, ?)",
                params![memory_id, record_search_text(record)],
            )
            .db()?;
        Ok(())
    }

    fn version_row(
        &self,
        memory_id: i64,
        record: &MemoryRecord,
        changed_by: &str,
        reason: &str,
    ) -> LaiResult<()> {
        let reason: String = reason.chars().take(500).collect();
        self.conn
            .execute_cached(
                "INSERT INTO memory_versions (memory_id, version, content, object, status, verification, confidence, \
                 importance, changed_by, change_reason, changed_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    memory_id,
                    record.version,
                    record.content,
                    record.object,
                    record.status.as_str(),
                    record.verification.as_str(),
                    record.confidence,
                    record.importance,
                    changed_by,
                    reason,
                    iso(&self.now),
                ],
            )
            .db()?;
        Ok(())
    }

    fn insert_tags(&self, memory_id: i64, tags: &[String]) -> LaiResult<()> {
        for tag in unique(tags.iter().cloned()) {
            self.conn
                .execute_cached(
                    "INSERT INTO memory_tags (memory_id, tag) VALUES (?, ?)",
                    params![memory_id, tag],
                )
                .db()?;
        }
        Ok(())
    }

    fn insert_sources(
        &self,
        memory_id: i64,
        sources: &[ResolvedSource],
        added_by: &str,
    ) -> LaiResult<()> {
        for src in sources {
            let source_memory_id = match src.memory_uid {
                Some(uid) => Some(self.id_of(uid)?),
                None => None,
            };
            self.conn
                .execute_cached(
                    "INSERT INTO memory_sources (memory_id, source_kind, archive_event_id, source_memory_id, excerpt, \
                     trust, added_by, added_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
                    params![
                        memory_id,
                        src.kind.as_str(),
                        src.archive_event_id,
                        source_memory_id,
                        src.excerpt,
                        src.trust.as_str(),
                        added_by,
                        iso(&self.now),
                    ],
                )
                .db()?;
        }
        Ok(())
    }
}

impl MemoryTx for Tx<'_> {
    fn now(&self) -> Timestamp {
        self.now
    }

    fn event(&self, event_id: i64) -> LaiResult<Option<ArchiveEvent>> {
        Ok(query_events(
            self.conn,
            &format!("SELECT {EVENT_COLS} FROM archive_events WHERE id = ?"),
            &in_params(&[event_id]),
        )?
        .into_iter()
        .next())
    }

    fn archive(&self, events: Vec<NewArchiveEvent>) -> LaiResult<Vec<ArchiveEvent>> {
        let mut out = Vec::with_capacity(events.len());
        for ev in events {
            ev.validate()?;
            let digest = sha(&ev.content);
            let inserted = self
                .conn
                .execute_cached(
                    "INSERT INTO archive_events (event_uid, session_id, task_id, kind, role, trust, content, metadata, \
                     token_count, content_sha256, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                     ON CONFLICT (event_uid) DO NOTHING",
                    params![
                        ev.event_uid,
                        ev.session_id.map(|u| u.to_string()),
                        ev.task_id.map(|u| u.to_string()),
                        ev.kind.as_str(),
                        ev.role,
                        ev.trust.as_str(),
                        ev.content,
                        dumps(&JsonValue::Object(ev.metadata.clone()), Dumps::UNICODE),
                        ev.token_count,
                        digest,
                        iso(&self.now),
                    ],
                )
                .db()?;
            if inserted > 0 {
                let rowid = self.conn.last_insert_rowid();
                self.conn
                    .execute_cached(
                        "INSERT INTO archive_events_fts (rowid, search_text) VALUES (?, ?)",
                        params![rowid, index_text(&ev.content)],
                    )
                    .db()?;
            }
            let mut p = Params::new();
            p.text(ev.event_uid.clone());
            let stored = query_events(
                self.conn,
                &format!("SELECT {EVENT_COLS} FROM archive_events WHERE event_uid = ?"),
                &p,
            )?
            .into_iter()
            .next()
            .ok_or_else(|| LaiError::internal("archived event vanished"))?;
            if stored.content_sha256 != digest {
                return Err(LaiError::storage(
                    "archive event already exists with different content",
                )
                .detail("event_uid", ev.event_uid));
            }
            out.push(stored);
        }
        Ok(out)
    }

    fn memory(&self, uid: Uuid) -> LaiResult<Option<MemoryRecord>> {
        match self.row_id(uid)? {
            None => Ok(None),
            Some(id) => Ok(self.records(&[id])?.into_iter().next()),
        }
    }

    fn related_candidates(
        &self,
        subject: &str,
        predicate: Option<&str>,
        content_norm: &str,
        _kind: MemoryKind,
    ) -> LaiResult<Vec<MemoryRecord>> {
        let mut p = Params::new();
        p.text(content_norm)
            .opt_text(predicate.map(str::to_string))
            .text(subject)
            .opt_text(predicate.map(str::to_string));
        let ids = ids_query(
            self.conn,
            "SELECT id FROM memories WHERE status IN ('candidate', 'active', 'disputed') AND (\
             content_norm = ? OR (? IS NOT NULL AND subject = ? AND predicate = ?)) ORDER BY id",
            &p,
        )?;
        self.records(&ids)
    }

    fn insert_memory(
        &self,
        new: MemoryInsert,
        created_by: &str,
        reason: &str,
    ) -> LaiResult<MemoryRecord> {
        new.validate()?;
        let now = iso(&self.now);
        self.conn
            .execute_cached(
                "INSERT INTO memories (uid, kind, subject, predicate, object, content, content_norm, status, verification, \
                 sensitivity, confidence, importance, version, session_id, task_id, created_by, created_at, updated_at, \
                 valid_until) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?, ?, ?, ?, ?)",
                params![
                    new.uid.to_string(),
                    new.kind.as_str(),
                    new.subject,
                    new.predicate,
                    new.object,
                    new.content,
                    new.content_norm,
                    new.status.as_str(),
                    new.verification.as_str(),
                    new.sensitivity.as_str(),
                    new.confidence,
                    new.importance,
                    new.session_id.map(|u| u.to_string()),
                    new.task_id.map(|u| u.to_string()),
                    created_by,
                    now,
                    now,
                    iso_opt(new.valid_until.as_ref()),
                ],
            )
            .db()?;
        let memory_id = self.conn.last_insert_rowid();
        self.insert_tags(memory_id, &new.tags)?;
        self.insert_sources(memory_id, &new.sources, created_by)?;
        let record = self.one_record(memory_id)?;
        self.version_row(memory_id, &record, created_by, reason)?;
        self.reindex(memory_id, &record)?;
        Ok(record)
    }

    fn update_memory(
        &self,
        uid: Uuid,
        changes: MemoryChanges,
        changed_by: &str,
        reason: &str,
    ) -> LaiResult<MemoryRecord> {
        changes.validate()?;
        let memory_id = self.id_of(uid)?;
        let before = self.one_record(memory_id)?;
        let mut sets: Vec<&str> = Vec::new();
        let mut p = Params::new();
        if let Some(v) = &changes.content {
            sets.push("content = ?");
            p.text(v.clone());
        }
        if let Some(v) = &changes.content_norm {
            sets.push("content_norm = ?");
            p.text(v.clone());
        }
        if let Some(v) = &changes.object {
            sets.push("object = ?");
            p.text(v.clone());
        }
        if let Some(v) = changes.confidence {
            sets.push("confidence = ?");
            p.real(v);
        }
        if let Some(v) = changes.importance {
            sets.push("importance = ?");
            p.real(v);
        }
        if let Some(v) = changes.status {
            sets.push("status = ?");
            p.text(v.as_str());
        }
        if let Some(v) = changes.verification {
            sets.push("verification = ?");
            p.text(v.as_str());
        }
        if let Some(v) = changes.sensitivity {
            sets.push("sensitivity = ?");
            p.text(v.as_str());
        }
        if let Some(v) = changes.superseded_by {
            sets.push("superseded_by = ?");
            p.int(self.id_of(v)?);
        }
        // A change of content, object, status or verification adds a version.
        let versioned = changes
            .content
            .as_ref()
            .is_some_and(|c| *c != before.content)
            || changes
                .object
                .as_ref()
                .is_some_and(|o| Some(o) != before.object.as_ref())
            || changes.status.is_some_and(|s| s != before.status)
            || changes
                .verification
                .is_some_and(|v| v != before.verification);
        if versioned {
            sets.push("version = version + 1");
        }
        sets.push("updated_at = ?");
        p.text(iso(&self.now));
        p.int(memory_id);
        self.conn
            .execute_cached(
                &format!("UPDATE memories SET {} WHERE id = ?", sets.join(", ")),
                p.as_params(),
            )
            .db()?;
        if let Some(tags) = &changes.tags {
            self.conn
                .execute_cached("DELETE FROM memory_tags WHERE memory_id = ?", [memory_id])
                .db()?;
            self.insert_tags(memory_id, tags)?;
        }
        let after = self.one_record(memory_id)?;
        if versioned {
            self.version_row(memory_id, &after, changed_by, reason)?;
        }
        self.reindex(memory_id, &after)?;
        Ok(after)
    }

    fn add_sources(
        &self,
        uid: Uuid,
        sources: Vec<ResolvedSource>,
        added_by: &str,
    ) -> LaiResult<()> {
        let id = self.id_of(uid)?;
        self.insert_sources(id, &sources, added_by)
    }

    fn link(
        &self,
        from_uid: Uuid,
        to_uid: Uuid,
        relation: LinkRelation,
        confidence: f64,
        created_by: &str,
    ) -> LaiResult<()> {
        let from = self.id_of(from_uid)?;
        let to = self.id_of(to_uid)?;
        self.conn
            .execute_cached(
                "INSERT INTO memory_links (from_id, to_id, relation, confidence, created_by, created_at) \
                 VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT DO UPDATE SET confidence = max(confidence, excluded.confidence)",
                params![from, to, relation.as_str(), confidence, created_by, iso(&self.now)],
            )
            .db()?;
        Ok(())
    }

    fn save_summaries(&self, s: ConsolidationSummaries) -> LaiResult<()> {
        let now = iso(&self.now);
        // A retry of a failed run for the same generation replaces that run's (never used) summaries.
        for table in ["context_summaries", "handoff_summaries"] {
            self.conn
                .execute_cached(
                    &format!(
                        "DELETE FROM {table} WHERE session_id = ? AND generation = ? AND run_id <> ?"
                    ),
                    params![s.session_id.to_string(), s.generation, s.run_id.to_string()],
                )
                .db()?;
        }
        self.conn
            .execute_cached(
                "INSERT INTO context_summaries (session_id, generation, content, token_count, covers_to_item, run_id, \
                 model_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT (run_id) DO NOTHING",
                params![
                    s.session_id.to_string(),
                    s.generation,
                    s.compact,
                    s.compact_tokens,
                    s.covers_to_item,
                    s.run_id.to_string(),
                    s.model_id,
                    now
                ],
            )
            .db()?;
        self.conn
            .execute_cached(
                "INSERT INTO handoff_summaries (session_id, generation, content, open_tasks, run_id, model_id, created_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?) ON CONFLICT (run_id) DO NOTHING",
                params![
                    s.session_id.to_string(),
                    s.generation,
                    s.handoff,
                    dumps(&JsonValue::Array(s.open_tasks.clone()), Dumps::UNICODE),
                    s.run_id.to_string(),
                    s.model_id,
                    now
                ],
            )
            .db()?;
        Ok(())
    }

    fn set_run_stage(&self, run_id: Uuid, stage: &str, state: Option<JsonMap>) -> LaiResult<()> {
        let changed = match state {
            None => self.conn.execute_cached(
                "UPDATE consolidation_runs SET stage = ?, updated_at = ? WHERE id = ?",
                params![stage, iso(&self.now), run_id.to_string()],
            ),
            Some(state) => self.conn.execute_cached(
                "UPDATE consolidation_runs SET stage = ?, state = ?, updated_at = ? WHERE id = ?",
                params![
                    stage,
                    dumps(&JsonValue::Object(state), Dumps::UNICODE),
                    iso(&self.now),
                    run_id.to_string()
                ],
            ),
        }
        .db()?;
        // Its conversation was deleted meanwhile: nothing of it may be written any more.
        if changed == 0 {
            return Err(LaiError::not_found("the consolidation run is gone"));
        }
        Ok(())
    }
}

/// Archive inside a transaction the caller already holds (e.g. with the chat transcript row).
pub fn archive_in(conn: &Connection, events: Vec<NewArchiveEvent>) -> LaiResult<Vec<ArchiveEvent>> {
    Tx::new(conn).archive(events)
}

/// The long-term memory store (Python `SqliteMemoryStore`).
pub struct SqliteMemoryStore {
    db: Arc<SqliteDatabase>,
}

impl SqliteMemoryStore {
    pub fn new(db: Arc<SqliteDatabase>) -> Self {
        Self { db }
    }

    pub fn database(&self) -> &Arc<SqliteDatabase> {
        &self.db
    }

    async fn read<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Tx<'_>) -> LaiResult<T> + Send + 'static,
    ) -> LaiResult<T> {
        self.db.run(move |conn| f(&Tx::new(conn))).await
    }

    async fn write<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Tx<'_>) -> LaiResult<T> + Send + 'static,
    ) -> LaiResult<T> {
        self.db
            .run(move |conn| transaction(conn, |conn| f(&Tx::new(conn))))
            .await
    }

    fn filters(q: &MemoryQuery, now: &str) -> (String, Params) {
        let mut sql = format!(" AND m.status IN ({})", marks(q.statuses.len()));
        let mut p = Params::new();
        for s in &q.statuses {
            p.text(s.as_str());
        }
        if let Some(kinds) = q.kinds.as_ref().filter(|k| !k.is_empty()) {
            sql.push_str(&format!(" AND m.kind IN ({})", marks(kinds.len())));
            for k in kinds {
                p.text(k.as_str());
            }
        }
        if !q.include_sensitive {
            sql.push_str(" AND m.sensitivity <> 'sensitive'");
        }
        if q.min_confidence > 0.0 {
            sql.push_str(" AND m.confidence >= ?");
            p.real(q.min_confidence);
        }
        if let Some(tags) = q.tags.as_ref().filter(|t| !t.is_empty()) {
            sql.push_str(&format!(
                " AND EXISTS (SELECT 1 FROM memory_tags t WHERE t.memory_id = m.id AND t.tag IN ({}))",
                marks(tags.len())
            ));
            for t in tags {
                p.text(t.clone());
            }
        }
        sql.push_str(" AND (m.valid_until IS NULL OR m.valid_until > ?)");
        p.text(now);
        // Working memory is only visible inside its own session / task.
        sql.push_str(" AND (m.kind <> 'working' OR m.session_id = ? OR m.task_id = ?)");
        p.text(q.session_id.map(|u| u.to_string()).unwrap_or_default());
        p.text(q.task_id.map(|u| u.to_string()).unwrap_or_default());
        (sql, p)
    }
}

/// Everything [`erase_sync`] needs.
struct Erasure {
    request_id: Uuid,
    target: ErasureTarget,
    target_id: Option<String>,
    requested_by: String,
    reason: Option<String>,
    cutoff: Option<Timestamp>,
}

/// Summaries whose messages are all gone go with them, and so does the text their consolidation run
/// kept. One that still covers a kept message stays until that message expires too. Open runs are
/// left alone: they still need theirs.
fn erase_expired_summaries(conn: &Connection) -> LaiResult<i64> {
    let covered = "session_id = r.session_id AND id <= r.retire_to_item";
    let runs = strings_query(
        conn,
        &format!(
            "SELECT r.id FROM consolidation_runs r WHERE r.stage IN ('completed', 'failed') \
             AND NOT EXISTS (SELECT 1 FROM memory_items WHERE {covered})"
        ),
        &Params::new(),
    )?;
    let mut n = 0;
    for run in &runs {
        n += conn
            .execute_cached("DELETE FROM context_summaries WHERE run_id = ?", [run])
            .db()? as i64;
        n += conn
            .execute_cached("DELETE FROM handoff_summaries WHERE run_id = ?", [run])
            .db()? as i64;
        conn.execute_cached(
            "UPDATE consolidation_runs SET state = '{}' WHERE id = ? AND state <> '{}'",
            [run],
        )
        .db()?;
    }
    Ok(n)
}

fn erase_rows(conn: &Connection, e: &Erasure) -> LaiResult<IndexMap<String, i64>> {
    let mut removed: IndexMap<String, i64> = IndexMap::new();
    conn.execute_cached(
        "INSERT INTO erasure_requests (id, target_kind, target_id, requested_by, reason, state, created_at) \
         VALUES (?, ?, ?, ?, ?, 'executing', ?)",
        params![
            e.request_id.to_string(),
            e.target.as_str(),
            e.target_id,
            e.requested_by,
            e.reason,
            iso(&Timestamp::now())
        ],
    )
    .db()?;
    let tid = e.target_id.clone().map(Value::Text).unwrap_or(Value::Null);
    let shown_id = e.target_id.clone().unwrap_or_else(|| "None".into());
    let mut one = Params::new();
    one.push(tid.clone());
    let mut event_ids: Vec<i64> = Vec::new();
    let mut memory_ids: BTreeSet<i64> = BTreeSet::new();
    let mut items: Vec<i64> = Vec::new();
    match e.target {
        ErasureTarget::Memory => {
            let ids = ids_query(conn, "SELECT id FROM memories WHERE uid = ?", &one)?;
            let Some(id) = ids.first() else {
                return Err(LaiError::not_found("memory not found").detail("uid", shown_id));
            };
            memory_ids.insert(*id);
        }
        ErasureTarget::Event => {
            let n: i64 = match e.target_id.as_deref() {
                None | Some("") => 0,
                Some(text) => text.trim().parse().map_err(|_| {
                    LaiError::validation(format!(
                        "invalid literal for int() with base 10: '{text}'"
                    ))
                })?,
            };
            event_ids = ids_query(
                conn,
                "SELECT id FROM archive_events WHERE id = ?",
                &in_params(&[n]),
            )?;
            if event_ids.is_empty() {
                return Err(LaiError::not_found("archive event not found").detail("id", shown_id));
            }
        }
        ErasureTarget::Session => {
            let task_ids = strings_query(
                conn,
                "SELECT id FROM agent_tasks WHERE session_id = ?",
                &one,
            )?;
            let list = if task_ids.is_empty() {
                "NULL".to_string()
            } else {
                marks(task_ids.len())
            };
            let mut p = Params::new();
            p.push(tid.clone());
            for t in &task_ids {
                p.text(t.clone());
            }
            event_ids = ids_query(
                conn,
                &format!(
                    "SELECT id FROM archive_events WHERE session_id = ? OR task_id IN ({list})"
                ),
                &p,
            )?;
            memory_ids.extend(ids_query(
                conn,
                "SELECT id FROM memories WHERE kind = 'working' AND session_id = ?",
                &one,
            )?);
        }
        ErasureTarget::Task => {
            event_ids = ids_query(
                conn,
                "SELECT id FROM archive_events WHERE task_id = ?",
                &one,
            )?;
            memory_ids.extend(ids_query(
                conn,
                "SELECT id FROM memories WHERE kind = 'working' AND task_id = ?",
                &one,
            )?);
        }
        ErasureTarget::Retention => {
            let Some(cutoff) = e.cutoff else {
                return Err(LaiError::validation("retention erasure needs a cutoff"));
            };
            let mut p = Params::new();
            p.text(iso(&cutoff));
            event_ids = ids_query(
                conn,
                "SELECT id FROM archive_events WHERE created_at < ?",
                &p,
            )?;
            items = ids_query(conn, "SELECT id FROM memory_items WHERE created_at < ?", &p)?;
        }
        ErasureTarget::All => {
            event_ids = ids_query(conn, "SELECT id FROM archive_events", &Params::new())?;
            memory_ids.extend(ids_query(conn, "SELECT id FROM memories", &Params::new())?);
        }
    }

    // Memories grounded in the erased events (decided before the cascade removes the links).
    let mut affected: BTreeSet<i64> = BTreeSet::new();
    for chunk in event_ids.chunks(500) {
        affected.extend(ids_query(
            conn,
            &format!(
                "SELECT DISTINCT memory_id FROM memory_sources WHERE archive_event_id IN ({})",
                marks(chunk.len())
            ),
            &in_params(chunk),
        )?);
    }
    if e.target == ErasureTarget::Retention {
        // Retention removes raw transcripts, not what the user asked to be remembered:
        // sources keep their short cited excerpt and stop pointing at the raw event.
        for chunk in event_ids.chunks(500) {
            conn.execute_cached(
                &format!(
                    "UPDATE OR IGNORE memory_sources SET source_kind = 'user_input', archive_event_id = NULL \
                     WHERE archive_event_id IN ({})",
                    marks(chunk.len())
                ),
                in_params(chunk).as_params(),
            )
            .db()?;
        }
        affected.clear();
    }
    // Transcript rows of erased message events.
    for chunk in event_ids.chunks(500) {
        let uids = strings_query(
            conn,
            &format!(
                "SELECT event_uid FROM archive_events WHERE id IN ({}) AND event_uid LIKE 'item:%'",
                marks(chunk.len())
            ),
            &in_params(chunk),
        )?;
        for uid in uids {
            let n = uid.split_once(':').map_or("", |(_, n)| n);
            items
                .push(n.parse().map_err(|_| {
                    LaiError::internal(format!("bad transcript event uid {uid:?}"))
                })?);
        }
    }
    let mut n_events = 0i64;
    for chunk in event_ids.chunks(500) {
        n_events += conn
            .execute_cached(
                &format!(
                    "DELETE FROM archive_events WHERE id IN ({})",
                    marks(chunk.len())
                ),
                in_params(chunk).as_params(),
            )
            .db()? as i64;
    }
    removed.insert("archive_events".into(), n_events);
    // Explicit memory targets, then every memory that lost all of its sources.
    let mut n_memories = 0i64;
    let mut pending: BTreeSet<i64> = memory_ids;
    let mut candidates: BTreeSet<i64> = affected;
    while !pending.is_empty() || !candidates.is_empty() {
        if !pending.is_empty() {
            let sorted: Vec<i64> = pending.iter().copied().collect();
            let mut derived: BTreeSet<i64> = BTreeSet::new();
            for chunk in sorted.chunks(500) {
                derived.extend(ids_query(
                    conn,
                    &format!(
                        "SELECT DISTINCT memory_id FROM memory_sources WHERE source_memory_id IN ({})",
                        marks(chunk.len())
                    ),
                    &in_params(chunk),
                )?);
            }
            for chunk in sorted.chunks(500) {
                n_memories += conn
                    .execute_cached(
                        &format!("DELETE FROM memories WHERE id IN ({})", marks(chunk.len())),
                        in_params(chunk).as_params(),
                    )
                    .db()? as i64;
            }
            candidates.extend(derived.difference(&pending).copied());
            pending.clear();
        }
        let mut orphans = BTreeSet::new();
        for mid in &candidates {
            if exists(conn, "SELECT 1 FROM memories WHERE id = ?", *mid)?
                && !exists(
                    conn,
                    "SELECT 1 FROM memory_sources WHERE memory_id = ?",
                    *mid,
                )?
            {
                orphans.insert(*mid);
            }
        }
        candidates.clear();
        pending = orphans;
    }
    removed.insert("memories".into(), n_memories);
    let item_ids: Vec<i64> = items
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut n_items = 0i64;
    for chunk in item_ids.chunks(500) {
        n_items += conn
            .execute_cached(
                &format!(
                    "DELETE FROM memory_items WHERE id IN ({})",
                    marks(chunk.len())
                ),
                in_params(chunk).as_params(),
            )
            .db()? as i64;
    }
    removed.insert("chat_messages".into(), n_items);
    if e.target == ErasureTarget::Retention {
        removed.insert("summaries".into(), erase_expired_summaries(conn)?);
    }
    match e.target {
        ErasureTarget::Session => {
            let tasks = conn
                .execute_cached("DELETE FROM agent_tasks WHERE session_id = ?", [&tid])
                .db()?;
            removed.insert("agent_tasks".into(), tasks as i64);
            let sessions = conn
                .execute_cached("DELETE FROM memory_sessions WHERE id = ?", [&tid])
                .db()?;
            removed.insert("sessions".into(), sessions as i64);
        }
        ErasureTarget::Task => {
            let tasks = conn
                .execute_cached("DELETE FROM agent_tasks WHERE id = ?", [&tid])
                .db()?;
            removed.insert("agent_tasks".into(), tasks as i64);
        }
        ErasureTarget::All => {
            let tasks = conn.execute_cached("DELETE FROM agent_tasks", []).db()?;
            removed.insert("agent_tasks".into(), tasks as i64);
            let items = conn.execute_cached("DELETE FROM memory_items", []).db()?;
            *removed.entry("chat_messages".into()).or_insert(0) += items as i64;
            let sessions = conn
                .execute_cached("DELETE FROM memory_sessions", [])
                .db()?;
            removed.insert("sessions".into(), sessions as i64);
        }
        _ => {}
    }
    let removed_json = serde_json::to_value(&removed).unwrap_or(JsonValue::Null);
    conn.execute_cached(
        "UPDATE erasure_requests SET state = 'done', removed = ?, finished_at = ? WHERE id = ?",
        params![
            dumps(&removed_json, Dumps::DEFAULT),
            iso(&Timestamp::now()),
            e.request_id.to_string()
        ],
    )
    .db()?;
    Ok(removed)
}

fn erase_sync(conn: &Connection, e: Erasure) -> LaiResult<ErasureReport> {
    conn.execute_batch("PRAGMA secure_delete = ON").db()?;
    let removed = transaction(conn, |conn| erase_rows(conn, &e))?;
    // Merge FTS segments so deleted terms leave the index, and move the WAL into the database.
    for table in ["memories_fts", "archive_events_fts", "memory_items_fts"] {
        conn.execute_cached(
            &format!("INSERT INTO {table} ({table}) VALUES ('optimize')"),
            [],
        )
        .db()?;
    }
    conn.query_row_cached("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .db()?;
    Ok(ErasureReport {
        request_id: e.request_id,
        target: e.target,
        removed,
    })
}

#[async_trait]
impl MemoryStore for SqliteMemoryStore {
    async fn transact_boxed(&self, f: TxFn) -> LaiResult<Box<dyn Any + Send>> {
        self.write(move |tx| f(tx as &dyn MemoryTx)).await
    }

    async fn archive(&self, events: Vec<NewArchiveEvent>) -> LaiResult<Vec<ArchiveEvent>> {
        self.write(move |tx| tx.archive(events)).await
    }

    async fn events(&self, ids: Vec<i64>) -> LaiResult<Vec<ArchiveEvent>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.read(move |tx| {
            query_events(
                tx.conn,
                &format!(
                    "SELECT {EVENT_COLS} FROM archive_events WHERE id IN ({}) ORDER BY id",
                    marks(ids.len())
                ),
                &in_params(&ids),
            )
        })
        .await
    }

    async fn session_events(
        &self,
        session_id: Uuid,
        kinds: Option<Vec<ArchiveKind>>,
        after_id: i64,
        limit: i64,
    ) -> LaiResult<Vec<ArchiveEvent>> {
        self.read(move |tx| {
            let mut sql =
                format!("SELECT {EVENT_COLS} FROM archive_events WHERE session_id = ? AND id > ?");
            let mut p = Params::new();
            p.text(session_id.to_string()).int(after_id);
            if let Some(kinds) = kinds.filter(|k| !k.is_empty()) {
                sql.push_str(&format!(" AND kind IN ({})", marks(kinds.len())));
                for k in kinds {
                    p.text(k.as_str());
                }
            }
            sql.push_str(" ORDER BY id LIMIT ?");
            p.int(limit);
            query_events(tx.conn, &sql, &p)
        })
        .await
    }

    async fn events_after(&self, after_id: i64, limit: i64) -> LaiResult<Vec<ArchiveEvent>> {
        self.read(move |tx| {
            query_events(
                tx.conn,
                &format!(
                    "SELECT {EVENT_COLS} FROM archive_events WHERE id > ? ORDER BY id LIMIT ?"
                ),
                &in_params(&[after_id, limit]),
            )
        })
        .await
    }

    async fn event_by_uid(&self, event_uid: &str) -> LaiResult<Option<ArchiveEvent>> {
        let uid = event_uid.to_string();
        self.read(move |tx| {
            let mut p = Params::new();
            p.text(uid);
            Ok(query_events(
                tx.conn,
                &format!("SELECT {EVENT_COLS} FROM archive_events WHERE event_uid = ?"),
                &p,
            )?
            .into_iter()
            .next())
        })
        .await
    }

    async fn any_local_only(&self, event_ids: Vec<i64>) -> LaiResult<bool> {
        self.db
            .run(move |conn| {
                for chunk in event_ids.chunks(500) {
                    let found: bool = conn
                        .query_row_cached(
                            &format!(
                                "SELECT EXISTS (SELECT 1 FROM archive_events e \
                                 LEFT JOIN memory_sessions s ON s.id = e.session_id \
                                 LEFT JOIN agent_tasks t ON t.id = e.task_id \
                                 WHERE e.id IN ({}) AND (s.local_only = 1 OR t.local_only = 1))",
                                marks(chunk.len())
                            ),
                            in_params(chunk).as_params(),
                            |r| r.get(0),
                        )
                        .db()?;
                    if found {
                        return Ok(true);
                    }
                }
                Ok(false)
            })
            .await
    }

    async fn search_archive(
        &self,
        text: &str,
        session_id: Option<Uuid>,
        kinds: Option<Vec<ArchiveKind>>,
        limit: i64,
    ) -> LaiResult<Vec<(ArchiveEvent, f64)>> {
        let Some(matcher) = match_expression(text, MatchMode::Any, DEFAULT_MAX_WORDS) else {
            return Ok(Vec::new());
        };
        self.read(move |tx| {
            let cols: Vec<String> = EVENT_COLS
                .split(',')
                .map(|c| format!("e.{}", c.trim()))
                .collect();
            let mut sql = format!(
                "SELECT {}, bm25(archive_events_fts) FROM archive_events_fts \
                 JOIN archive_events e ON e.id = archive_events_fts.rowid WHERE archive_events_fts MATCH ?",
                cols.join(", ")
            );
            let mut p = Params::new();
            p.text(matcher);
            if let Some(session_id) = session_id {
                sql.push_str(" AND e.session_id = ?");
                p.text(session_id.to_string());
            }
            if let Some(kinds) = kinds.filter(|k| !k.is_empty()) {
                sql.push_str(&format!(" AND e.kind IN ({})", marks(kinds.len())));
                for k in kinds {
                    p.text(k.as_str());
                }
            }
            sql.push_str(" ORDER BY bm25(archive_events_fts) LIMIT ?");
            p.int(limit);
            let mut stmt = tx.conn.prepare_cached(&sql).db()?;
            let rows = stmt
                .query_map(p.as_params(), |r| Ok((event_row(r)?, r.get::<_, f64>(12)?)))
                .db()?
                .collect::<rusqlite::Result<Vec<_>>>()
                .db()?;
            rows.into_iter()
                .map(|(row, score)| Ok((event(row)?, -score)))
                .collect()
        })
        .await
    }

    async fn get(&self, uid: Uuid) -> LaiResult<Option<MemoryRecord>> {
        self.read(move |tx| tx.memory(uid)).await
    }

    async fn detail(&self, uid: Uuid) -> LaiResult<Option<MemoryDetail>> {
        self.read(move |tx| {
            let Some(mid) = tx.row_id(uid)? else {
                return Ok(None);
            };
            let record = tx.one_record(mid)?;
            let versions = {
                let mut stmt = tx
                    .conn
                    .prepare_cached(
                        "SELECT version, content, object, status, verification, confidence, importance, changed_by, \
                         change_reason, changed_at FROM memory_versions WHERE memory_id = ? ORDER BY version",
                    )
                    .db()?;
                let rows = stmt
                    .query_map([mid], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, f64>(5)?,
                            r.get::<_, f64>(6)?,
                            r.get::<_, String>(7)?,
                            r.get::<_, String>(8)?,
                            r.get::<_, String>(9)?,
                        ))
                    })
                    .db()?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .db()?;
                rows.into_iter()
                    .map(|r| {
                        Ok(MemoryVersion {
                            version: r.0,
                            content: r.1,
                            object: r.2,
                            status: parse_enum(&r.3)?,
                            verification: parse_enum(&r.4)?,
                            confidence: r.5,
                            importance: r.6,
                            changed_by: r.7,
                            change_reason: r.8,
                            changed_at: parse_ts(&r.9)?,
                        })
                    })
                    .collect::<LaiResult<Vec<_>>>()?
            };
            let links = {
                let mut stmt = tx
                    .conn
                    .prepare_cached(
                        "SELECT m.uid, l.relation, 'out', l.confidence FROM memory_links l JOIN memories m ON m.id = l.to_id \
                         WHERE l.from_id = ? UNION ALL \
                         SELECT m.uid, l.relation, 'in', l.confidence FROM memory_links l JOIN memories m ON m.id = l.from_id \
                         WHERE l.to_id = ?",
                    )
                    .db()?;
                let rows = stmt
                    .query_map([mid, mid], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, f64>(3)?,
                        ))
                    })
                    .db()?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .db()?;
                rows.into_iter()
                    .map(|(other, relation, direction, confidence)| {
                        Ok(MemoryLink {
                            other_uid: parse_uuid(&other)?,
                            relation: parse_enum(&relation)?,
                            direction,
                            confidence,
                        })
                    })
                    .collect::<LaiResult<Vec<_>>>()?
            };
            Ok(Some(MemoryDetail {
                memory: record,
                versions,
                links,
            }))
        })
        .await
    }

    async fn search_fts(&self, q: MemoryQuery, limit: i64) -> LaiResult<Vec<StoredFtsHit>> {
        let Some(matcher) = match_expression(&q.text, MatchMode::Any, DEFAULT_MAX_WORDS) else {
            return Ok(Vec::new());
        };
        self.read(move |tx| {
            let (filters, fp) = Self::filters(&q, &iso(&tx.now));
            let mut p = Params::new();
            p.text(matcher);
            p.0.extend(fp.0);
            p.int(limit);
            let mut stmt = tx
                .conn
                .prepare_cached(&format!(
                    "SELECT m.uid, bm25(memories_fts) FROM memories_fts JOIN memories m ON m.id = memories_fts.rowid \
                     WHERE memories_fts MATCH ?{filters} ORDER BY bm25(memories_fts) LIMIT ?"
                ))
                .db()?;
            let rows = stmt
                .query_map(p.as_params(), |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?)))
                .db()?
                .collect::<rusqlite::Result<Vec<_>>>()
                .db()?;
            rows.into_iter()
                .map(|(uid, bm25)| {
                    Ok(StoredFtsHit {
                        uid: parse_uuid(&uid)?,
                        bm25,
                    })
                })
                .collect()
        })
        .await
    }

    async fn list_memories(&self, q: MemoryQuery, offset: i64) -> LaiResult<Vec<MemoryRecord>> {
        self.read(move |tx| {
            let (filters, mut p) = Self::filters(&q, &iso(&tx.now));
            p.int(q.limit).int(offset);
            let ids = ids_query(
                tx.conn,
                &format!(
                    "SELECT m.id FROM memories m WHERE 1 = 1{filters} \
                     ORDER BY m.importance DESC, m.updated_at DESC LIMIT ? OFFSET ?"
                ),
                &p,
            )?;
            tx.records(&ids)
        })
        .await
    }

    async fn records(&self, uids: Vec<Uuid>) -> LaiResult<Vec<MemoryRecord>> {
        self.read(move |tx| {
            let mut ids = Vec::new();
            for uid in uids {
                if let Some(id) = tx.row_id(uid)? {
                    ids.push(id);
                }
            }
            tx.records(&ids)
        })
        .await
    }

    async fn touch(&self, uids: Vec<Uuid>) -> LaiResult<()> {
        if uids.is_empty() {
            return Ok(());
        }
        self.write(move |tx| {
            let now = iso(&tx.now);
            let mut stmt = tx
                .conn
                .prepare_cached(
                    "UPDATE memories SET access_count = access_count + 1, last_accessed_at = ? WHERE uid = ?",
                )
                .db()?;
            for uid in uids {
                stmt.execute(params![now, uid.to_string()]).db()?;
            }
            Ok(())
        })
        .await
    }

    async fn embeddings(&self, model: &str) -> LaiResult<Vec<(Uuid, Vec<u8>)>> {
        let model = model.to_string();
        self.read(move |tx| {
            let mut stmt = tx
                .conn
                .prepare_cached(
                    "SELECT m.uid, e.vector FROM memory_embeddings e JOIN memories m ON m.id = e.memory_id \
                     WHERE e.model = ? AND m.status IN ('candidate', 'active', 'disputed')",
                )
                .db()?;
            let rows = stmt
                .query_map([model], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)))
                .db()?
                .collect::<rusqlite::Result<Vec<_>>>()
                .db()?;
            rows.into_iter()
                .map(|(uid, vector)| Ok((parse_uuid(&uid)?, vector)))
                .collect()
        })
        .await
    }

    async fn has_embeddings(&self, model: &str, statuses: Vec<MemoryStatus>) -> LaiResult<bool> {
        let mut p = Params::new();
        p.text(model.to_string());
        for status in &statuses {
            p.text(status.as_str().to_string());
        }
        let m = marks(statuses.len());
        self.read(move |tx| {
            tx.conn
                .query_row_cached(
                    &format!(
                        "SELECT EXISTS (SELECT 1 FROM memory_embeddings e JOIN memories m ON m.id = e.memory_id \
                         WHERE e.model = ? AND m.status IN ({m}))"
                    ),
                    p.as_params(),
                    |r| r.get(0),
                )
                .db()
        })
        .await
    }

    async fn nearest(&self, model: &str, query: Vec<f64>, limit: usize) -> LaiResult<Vec<Uuid>> {
        let model = model.to_string();
        self.read(move |tx| {
            let mut stmt = tx
                .conn
                .prepare_cached(
                    "SELECT m.uid, e.vector FROM memory_embeddings e JOIN memories m ON m.id = e.memory_id \
                     WHERE e.model = ? AND m.status IN ('candidate', 'active', 'disputed')",
                )
                .db()?;
            let mut rows = stmt.query([model]).db()?;
            let mut scored = Vec::new();
            // Scored in SQLite's own page memory: nothing but the score and the id is kept.
            while let Some(row) = rows.next().db()? {
                let blob = row.get_ref(1).db()?.as_blob().map_err(|e| {
                    LaiError::internal(format!("bad stored vector: {e}"))
                })?;
                if let Some(score) = dot_f32_le(blob, &query) {
                    let uid = row.get_ref(0).db()?;
                    let uid = uid.as_str().map_err(|e| {
                        LaiError::internal(format!("bad stored uuid: {e}"))
                    })?;
                    scored.push((score, parse_uuid(uid)?));
                }
            }
            Ok(best_first(scored, limit))
        })
        .await
    }

    async fn put_embedding(
        &self,
        uid: Uuid,
        model: &str,
        vector: Vec<u8>,
        dim: i64,
        content_sha256: &str,
    ) -> LaiResult<()> {
        let model = model.to_string();
        let digest = content_sha256.to_string();
        self.write(move |tx| {
            let id = tx.id_of(uid)?;
            tx.conn
                .execute_cached(
                    "INSERT INTO memory_embeddings (memory_id, model, dim, vector, content_sha256, created_at) \
                     VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT (memory_id, model) DO UPDATE SET vector = excluded.vector, \
                     dim = excluded.dim, content_sha256 = excluded.content_sha256, created_at = excluded.created_at",
                    params![id, model, dim, vector, digest, iso(&tx.now)],
                )
                .db()?;
            Ok(())
        })
        .await
    }

    async fn stats(&self) -> LaiResult<IndexMap<String, i64>> {
        self.read(|tx| {
            let mut out: IndexMap<String, i64> = IndexMap::new();
            {
                let mut stmt = tx
                    .conn
                    .prepare_cached("SELECT status, count(*) FROM memories GROUP BY status")
                    .db()?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                    .db()?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .db()?;
                for (status, n) in rows {
                    out.insert(format!("memories_{status}"), n);
                }
            }
            let total: i64 = out
                .iter()
                .filter(|(k, _)| k.starts_with("memories_"))
                .map(|(_, v)| *v)
                .sum();
            out.insert("memories".into(), total);
            for table in [
                "archive_events",
                "context_summaries",
                "handoff_summaries",
                "agent_tasks",
            ] {
                let n: i64 = tx
                    .conn
                    .query_row_cached(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                    .db()?;
                out.insert(table.into(), n);
            }
            Ok(out)
        })
        .await
    }

    /// Working memories past `valid_until` are retired (status `retracted`, history kept).
    async fn expire_working(&self) -> LaiResult<i64> {
        self.write(|tx| {
            let mut p = Params::new();
            p.text(iso(&tx.now));
            let uids = strings_query(
                tx.conn,
                "SELECT uid FROM memories WHERE kind = 'working' AND status IN ('candidate', 'active') \
                 AND valid_until IS NOT NULL AND valid_until <= ?",
                &p,
            )?;
            for uid in &uids {
                tx.update_memory(
                    parse_uuid(uid)?,
                    MemoryChanges {
                        status: Some(MemoryStatus::Retracted),
                        ..MemoryChanges::default()
                    },
                    "core",
                    "expired",
                )?;
            }
            Ok(uids.len() as i64)
        })
        .await
    }

    /// Delete the target and everything derived from it, in one transaction.
    ///
    /// Propagation: archive events -> their memory sources (cascade) -> memories left without any
    /// source (repeated, since memories can be derived from memories) -> tags, versions, links,
    /// embeddings and FTS rows (cascade / triggers). Chat transcript rows of erased message events
    /// and, for sessions, summaries / runs / generations are removed with them.
    async fn erase(
        &self,
        target: ErasureTarget,
        target_id: Option<String>,
        requested_by: &str,
        reason: Option<String>,
        cutoff: Option<Timestamp>,
    ) -> LaiResult<ErasureReport> {
        let erasure = Erasure {
            request_id: Uuid::new_v4(),
            target,
            target_id,
            requested_by: requested_by.to_string(),
            reason,
            cutoff,
        };
        self.db.run(move |conn| erase_sync(conn, erasure)).await
    }

    /// Recreate both FTS indexes from the base tables (recovery after index damage).
    async fn rebuild_indexes(&self) -> LaiResult<(i64, i64)> {
        self.write(|tx| {
            let conn = tx.conn;
            conn.execute_cached("DELETE FROM archive_events_fts", [])
                .db()?;
            let events: Vec<(i64, String)> = {
                let mut stmt = conn
                    .prepare_cached("SELECT id, content FROM archive_events")
                    .db()?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .db()?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .db()?;
                rows
            };
            for (id, content) in &events {
                conn.execute_cached(
                    "INSERT INTO archive_events_fts (rowid, search_text) VALUES (?, ?)",
                    params![id, index_text(content)],
                )
                .db()?;
            }
            conn.execute_cached("DELETE FROM memories_fts", []).db()?;
            let ids = ids_query(conn, "SELECT id FROM memories", &Params::new())?;
            let records = tx.records(&ids)?;
            for (id, record) in ids.iter().zip(records.iter()) {
                conn.execute_cached(
                    "INSERT INTO memories_fts (rowid, search_text) VALUES (?, ?)",
                    params![id, record_search_text(record)],
                )
                .db()?;
            }
            Ok((events.len() as i64, ids.len() as i64))
        })
        .await
    }
}

// --------------------------------------------------------------------------- Phase 8.5: vectors

const SEARCHABLE: &str = "('candidate', 'active', 'disputed')";

/// One searchable memory with its stored vector metadata for `model` (if any).
struct VectorRow {
    id: i64,
    uid: String,
    content: String,
    dim: Option<i64>,
    digest: Option<String>,
}

fn vector_rows(
    conn: &Connection,
    model: &str,
    after_id: i64,
    limit: i64,
) -> LaiResult<Vec<VectorRow>> {
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT m.id, m.uid, m.content, e.dim, e.content_sha256 FROM memories m \
             LEFT JOIN memory_embeddings e ON e.memory_id = m.id AND e.model = ? \
             WHERE m.status IN {SEARCHABLE} AND m.id > ? ORDER BY m.id LIMIT ?"
        ))
        .db()?;
    let rows = stmt
        .query_map(params![model, after_id, limit], |r| {
            Ok(VectorRow {
                id: r.get(0)?,
                uid: r.get(1)?,
                content: r.get(2)?,
                dim: r.get(3)?,
                digest: r.get(4)?,
            })
        })
        .db()?
        .collect::<rusqlite::Result<Vec<_>>>()
        .db()?;
    Ok(rows)
}

impl VectorRow {
    fn current(&self, dim: i64) -> bool {
        self.dim == Some(dim)
            && self.digest.as_deref() == Some(content_sha256(&self.content).as_str())
    }
}

fn job_status(text: &str) -> LaiResult<ReindexJobStatus> {
    parse_enum(text)
}

#[async_trait]
impl EmbeddingIndexStore for SqliteMemoryStore {
    async fn coverage(&self, model: &str, dim: i64) -> LaiResult<EmbeddingCoverage> {
        let model = model.to_string();
        self.read(move |tx| {
            let mut out = EmbeddingCoverage::default();
            let mut after = 0;
            loop {
                let rows = vector_rows(tx.conn, &model, after, 1000)?;
                let Some(last) = rows.last() else { break };
                after = last.id;
                for row in &rows {
                    out.eligible += 1;
                    if row.current(dim) {
                        out.indexed += 1;
                    }
                }
            }
            out.stale = out.eligible - out.indexed;
            Ok(out)
        })
        .await
    }

    async fn pending(
        &self,
        model: &str,
        dim: i64,
        after_id: i64,
        limit: i64,
        force: bool,
    ) -> LaiResult<(Vec<EmbeddingWork>, Option<i64>)> {
        let model = model.to_string();
        let limit = limit.max(1);
        self.read(move |tx| {
            let mut work = Vec::new();
            let mut cursor = after_id;
            loop {
                let rows = vector_rows(tx.conn, &model, cursor, 500)?;
                if rows.is_empty() {
                    return Ok((work, None));
                }
                for row in rows {
                    cursor = row.id;
                    if force || !row.current(dim) {
                        work.push(EmbeddingWork {
                            memory_id: row.id,
                            uid: parse_uuid(&row.uid)?,
                            content: row.content,
                        });
                        if work.len() as i64 >= limit {
                            return Ok((work, Some(cursor)));
                        }
                    }
                }
            }
        })
        .await
    }

    async fn put_vector(
        &self,
        memory_id: i64,
        model: &str,
        dim: i64,
        vector: Vec<u8>,
        content_sha256: &str,
    ) -> LaiResult<bool> {
        let model = model.to_string();
        let digest = content_sha256.to_string();
        self.write(move |tx| {
            if !exists(tx.conn, "SELECT 1 FROM memories WHERE id = ?", memory_id)? {
                return Ok(false);
            }
            tx.conn
                .execute_cached(
                    "INSERT INTO memory_embeddings (memory_id, model, dim, vector, content_sha256, created_at) \
                     VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT (memory_id, model) DO UPDATE SET vector = excluded.vector, \
                     dim = excluded.dim, content_sha256 = excluded.content_sha256, created_at = excluded.created_at",
                    params![memory_id, model, dim, vector, digest, iso(&tx.now)],
                )
                .db()?;
            Ok(true)
        })
        .await
    }

    async fn purge_other_models(&self, keep_model: &str) -> LaiResult<i64> {
        let keep = keep_model.to_string();
        self.write(move |tx| {
            Ok(tx
                .conn
                .execute_cached("DELETE FROM memory_embeddings WHERE model <> ?", [keep])
                .db()? as i64)
        })
        .await
    }

    async fn save_job(&self, job: &EmbeddingReindexJob, cursor: i64) -> LaiResult<()> {
        let job = job.clone();
        self.write(move |tx| {
            tx.conn
                .execute_cached(
                    "INSERT INTO embedding_reindex_jobs (id, model_id, status, total, done, failed, force, cursor, \
                     pause_reason, error, started_at, updated_at, finished_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
                     ON CONFLICT (id) DO UPDATE SET status = excluded.status, total = excluded.total, \
                     done = excluded.done, failed = excluded.failed, cursor = excluded.cursor, \
                     pause_reason = excluded.pause_reason, error = excluded.error, \
                     updated_at = excluded.updated_at, finished_at = excluded.finished_at",
                    params![
                        job.id.to_string(),
                        job.model_id,
                        job.status.as_str(),
                        job.total,
                        job.done,
                        job.failed,
                        i64::from(job.force),
                        cursor,
                        job.pause_reason,
                        job.error,
                        iso(&job.started_at),
                        iso(&job.updated_at),
                        iso_opt(job.finished_at.as_ref()),
                    ],
                )
                .db()?;
            Ok(())
        })
        .await
    }

    async fn latest_job(&self) -> LaiResult<Option<(EmbeddingReindexJob, i64)>> {
        self.read(|tx| {
            let row = tx
                .conn
                .query_row_cached(
                    "SELECT id, model_id, status, total, done, failed, force, cursor, pause_reason, error, \
                     started_at, updated_at, finished_at FROM embedding_reindex_jobs \
                     ORDER BY started_at DESC, rowid DESC LIMIT 1",
                    [],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            [r.get::<_, i64>(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?],
                            r.get::<_, Option<String>>(8)?,
                            r.get::<_, Option<String>>(9)?,
                            [r.get::<_, String>(10)?, r.get(11)?],
                            r.get::<_, Option<String>>(12)?,
                        ))
                    },
                )
                .optional()
                .db()?;
            let Some((id, model_id, status, n, pause_reason, error, [started, updated], finished)) =
                row
            else {
                return Ok(None);
            };
            let job = EmbeddingReindexJob {
                id: parse_uuid(&id)?,
                model_id,
                status: job_status(&status)?,
                total: n[0],
                done: n[1],
                failed: n[2],
                force: n[3] != 0,
                pause_reason,
                error,
                started_at: parse_ts(&started)?,
                updated_at: parse_ts(&updated)?,
                finished_at: parse_ts_opt(finished)?,
            };
            Ok(Some((job, n[4])))
        })
        .await
    }
}
