//! In-memory memory store following the SQLite store's rules (copied from lai-application's
//! test_memory_manager.rs), with hooks that stand in for Python's monkeypatching.

use std::any::Any;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use indexmap::IndexMap;
use uuid::Uuid;

use lai_contracts::base::{utc_now, Timestamp};
use lai_contracts::components::memory::*;
use lai_contracts::errors::{LaiError, LaiResult};
use lai_contracts::text_search::normalize;

use super::Event;

// --------------------------------------------------------------------------- in-memory store

#[derive(Clone)]
struct Row {
    rec: MemoryRecord,
    content_norm: String,
    versions: Vec<MemoryVersion>,
}

#[derive(Clone, Default)]
struct State {
    events: Vec<ArchiveEvent>,
    memories: Vec<Row>,
    links: Vec<(Uuid, Uuid, LinkRelation, f64)>,
    embeddings: HashMap<(Uuid, String), (Vec<u8>, i64)>,
}

fn sha(text: &str) -> String {
    format!("{:x}", text.len())
}

fn filtered(q: &MemoryQuery, now: Timestamp, r: &MemoryRecord) -> bool {
    q.statuses.contains(&r.status)
        && q.kinds
            .as_ref()
            .map_or(true, |k| k.is_empty() || k.contains(&r.kind))
        && (q.include_sensitive || r.sensitivity != Sensitivity::Sensitive)
        && (q.min_confidence <= 0.0 || r.confidence >= q.min_confidence)
        && q.tags
            .as_ref()
            .map_or(true, |t| t.is_empty() || t.iter().any(|tag| r.tags.contains(tag)))
        && r.valid_until.map_or(true, |v| v > now)
        // Working memory is only visible inside its own session / task.
        && (r.kind != MemoryKind::Working
            || (q.session_id.is_some() && r.session_id == q.session_id)
            || (q.task_id.is_some() && r.task_id == q.task_id))
}

impl State {
    fn row(&self, uid: Uuid) -> Option<&Row> {
        self.memories.iter().find(|r| r.rec.uid == uid)
    }

    fn row_mut(&mut self, uid: Uuid) -> LaiResult<&mut Row> {
        self.memories
            .iter_mut()
            .find(|r| r.rec.uid == uid)
            .ok_or_else(|| LaiError::not_found("memory not found"))
    }

    fn version_row(row: &mut Row, by: &str, reason: &str, now: Timestamp) {
        let r = &row.rec;
        row.versions.push(MemoryVersion {
            version: r.version,
            content: r.content.clone(),
            object: r.object.clone(),
            status: r.status,
            verification: r.verification,
            confidence: r.confidence,
            importance: r.importance,
            changed_by: by.into(),
            change_reason: reason.into(),
            changed_at: now,
        });
    }

    fn add_sources(row: &mut Row, sources: Vec<ResolvedSource>, by: &str, now: Timestamp) {
        for s in sources {
            let exists =
                row.rec.sources.iter().any(|m| {
                    m.archive_event_id == s.archive_event_id && m.memory_uid == s.memory_uid
                });
            if !exists {
                row.rec.sources.push(MemorySource {
                    archive_event_id: s.archive_event_id,
                    memory_uid: s.memory_uid,
                    excerpt: s.excerpt,
                    trust: s.trust,
                    added_by: by.into(),
                    added_at: now,
                });
            }
        }
    }
}

struct Tx {
    state: Mutex<State>,
    now: Timestamp,
}

impl MemoryTx for Tx {
    fn now(&self) -> Timestamp {
        self.now
    }
    fn event(&self, event_id: i64) -> LaiResult<Option<ArchiveEvent>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .events
            .iter()
            .find(|e| e.id == event_id)
            .cloned())
    }
    fn archive(&self, events: Vec<NewArchiveEvent>) -> LaiResult<Vec<ArchiveEvent>> {
        let mut state = self.state.lock().unwrap();
        let mut out = Vec::new();
        for ev in events {
            if let Some(existing) = state.events.iter().find(|e| e.event_uid == ev.event_uid) {
                out.push(existing.clone());
                continue;
            }
            let stored = ArchiveEvent {
                id: state.events.len() as i64 + 1,
                content_sha256: sha(&ev.content),
                event_uid: ev.event_uid,
                session_id: ev.session_id,
                task_id: ev.task_id,
                kind: ev.kind,
                role: ev.role,
                trust: ev.trust,
                content: ev.content,
                metadata: ev.metadata,
                token_count: ev.token_count,
                created_at: self.now,
            };
            state.events.push(stored.clone());
            out.push(stored);
        }
        Ok(out)
    }
    fn memory(&self, uid: Uuid) -> LaiResult<Option<MemoryRecord>> {
        Ok(self.state.lock().unwrap().row(uid).map(|r| r.rec.clone()))
    }
    fn related_candidates(
        &self,
        subject: &str,
        predicate: Option<&str>,
        content_norm: &str,
        _kind: MemoryKind,
    ) -> LaiResult<Vec<MemoryRecord>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .memories
            .iter()
            .filter(|r| {
                matches!(
                    r.rec.status,
                    MemoryStatus::Candidate | MemoryStatus::Active | MemoryStatus::Disputed
                ) && (r.content_norm == content_norm
                    || (predicate.is_some()
                        && r.rec.subject == subject
                        && r.rec.predicate.as_deref() == predicate))
            })
            .map(|r| r.rec.clone())
            .collect())
    }
    fn insert_memory(
        &self,
        new: MemoryInsert,
        created_by: &str,
        reason: &str,
    ) -> LaiResult<MemoryRecord> {
        new.validate()?;
        let now = self.now;
        let mut row = Row {
            rec: MemoryRecord {
                uid: new.uid,
                kind: new.kind,
                subject: new.subject,
                predicate: new.predicate,
                object: new.object,
                content: new.content,
                status: new.status,
                verification: new.verification,
                sensitivity: new.sensitivity,
                confidence: new.confidence,
                importance: new.importance,
                version: 1,
                tags: new.tags,
                session_id: new.session_id,
                task_id: new.task_id,
                superseded_by: None,
                created_by: created_by.into(),
                created_at: now,
                updated_at: now,
                valid_until: new.valid_until,
                last_accessed_at: None,
                access_count: 0,
                sources: Vec::new(),
                local_only: false,
            },
            content_norm: new.content_norm,
            versions: Vec::new(),
        };
        State::add_sources(&mut row, new.sources, created_by, now);
        State::version_row(&mut row, created_by, reason, now);
        let record = row.rec.clone();
        self.state.lock().unwrap().memories.push(row);
        Ok(record)
    }
    fn update_memory(
        &self,
        uid: Uuid,
        c: MemoryChanges,
        changed_by: &str,
        reason: &str,
    ) -> LaiResult<MemoryRecord> {
        c.validate()?;
        let now = self.now;
        let mut state = self.state.lock().unwrap();
        let row = state.row_mut(uid)?;
        let before = row.rec.clone();
        let r = &mut row.rec;
        if let Some(v) = c.content {
            r.content = v;
        }
        if let Some(v) = c.content_norm {
            row.content_norm = v;
        }
        if let Some(v) = c.object {
            r.object = Some(v);
        }
        if let Some(v) = c.confidence {
            r.confidence = v;
        }
        if let Some(v) = c.importance {
            r.importance = v;
        }
        if let Some(v) = c.status {
            r.status = v;
        }
        if let Some(v) = c.verification {
            r.verification = v;
        }
        if let Some(v) = c.sensitivity {
            r.sensitivity = v;
        }
        if let Some(v) = c.superseded_by {
            r.superseded_by = Some(v);
        }
        if let Some(v) = c.tags {
            r.tags = v;
        }
        let versioned = r.content != before.content
            || r.object != before.object
            || r.status != before.status
            || r.verification != before.verification;
        if versioned {
            r.version += 1;
        }
        r.updated_at = now;
        if versioned {
            State::version_row(row, changed_by, reason, now);
        }
        Ok(row.rec.clone())
    }
    fn add_sources(
        &self,
        uid: Uuid,
        sources: Vec<ResolvedSource>,
        added_by: &str,
    ) -> LaiResult<()> {
        let now = self.now;
        let mut state = self.state.lock().unwrap();
        State::add_sources(state.row_mut(uid)?, sources, added_by, now);
        Ok(())
    }
    fn link(
        &self,
        from_uid: Uuid,
        to_uid: Uuid,
        relation: LinkRelation,
        confidence: f64,
        _created_by: &str,
    ) -> LaiResult<()> {
        let mut state = self.state.lock().unwrap();
        match state
            .links
            .iter_mut()
            .find(|l| l.0 == from_uid && l.1 == to_uid && l.2 == relation)
        {
            Some(link) => link.3 = link.3.max(confidence),
            None => state.links.push((from_uid, to_uid, relation, confidence)),
        }
        Ok(())
    }
    fn save_summaries(&self, _summaries: ConsolidationSummaries) -> LaiResult<()> {
        Ok(())
    }
    fn set_run_stage(
        &self,
        _run_id: Uuid,
        _stage: &str,
        _state: Option<lai_contracts::JsonMap>,
    ) -> LaiResult<()> {
        Ok(())
    }
}

#[derive(Default)]
pub struct MemStore {
    state: Mutex<State>,
    pub hooks: StoreHooks,
    /// Every archived event counts as part of a local-only conversation.
    pub local_only: AtomicBool,
}

/// Test hooks (Python's monkeypatching of `MemoryManager.archive` / `remember`).
#[derive(Default)]
pub struct StoreHooks {
    /// Hold archiving a task's goal event until this event is set.
    pub goal_gate: Mutex<Option<Arc<Event>>>,
    /// Set when a goal event reaches the gate.
    pub goal_entered: Event,
    /// Archiving fails with this error.
    pub fail_archive: Mutex<Option<LaiError>>,
    /// Archiving panics (an exception without an error code).
    pub panic_archive: std::sync::atomic::AtomicBool,
    /// Memory transactions (remember) fail.
    pub fail_transactions: std::sync::atomic::AtomicBool,
}

impl MemStore {
    fn read(&self) -> State {
        self.state.lock().unwrap().clone()
    }
}

/// A crude stand-in for the FTS5 index: a query term matches when the memory's normalized text
/// contains it (or, for 3+ characters, the term without its last character: a Korean particle).
fn term_hits(text: &str, query: &str) -> usize {
    normalize(query)
        .split_whitespace()
        .filter(|t| {
            let chars: Vec<char> = t.chars().collect();
            text.contains(*t)
                || (chars.len() >= 3
                    && text.contains(&chars[..chars.len() - 1].iter().collect::<String>()))
        })
        .count()
}

#[async_trait]
impl MemoryStore for MemStore {
    async fn any_local_only(&self, event_ids: Vec<i64>) -> LaiResult<bool> {
        Ok(!event_ids.is_empty() && self.local_only.load(Ordering::SeqCst))
    }

    async fn transact_boxed(&self, f: TxFn) -> LaiResult<Box<dyn Any + Send>> {
        if self
            .hooks
            .fail_transactions
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(LaiError::storage("episodic write failed"));
        }
        let tx = Tx {
            state: Mutex::new(self.read()),
            now: utc_now(),
        };
        let result = f(&tx)?;
        *self.state.lock().unwrap() = tx.state.into_inner().unwrap();
        Ok(result)
    }
    async fn archive(&self, events: Vec<NewArchiveEvent>) -> LaiResult<Vec<ArchiveEvent>> {
        if events.iter().any(|e| e.event_uid.starts_with("goal:")) {
            let gate = self.hooks.goal_gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                self.hooks.goal_entered.set();
                gate.wait().await;
            }
        }
        if let Some(err) = self.hooks.fail_archive.lock().unwrap().clone() {
            return Err(err);
        }
        if self
            .hooks
            .panic_archive
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            panic!("archive unavailable");
        }
        let tx = Tx {
            state: Mutex::new(self.read()),
            now: utc_now(),
        };
        let stored = tx.archive(events)?;
        *self.state.lock().unwrap() = tx.state.into_inner().unwrap();
        Ok(stored)
    }
    async fn events(&self, ids: Vec<i64>) -> LaiResult<Vec<ArchiveEvent>> {
        Ok(self
            .read()
            .events
            .into_iter()
            .filter(|e| ids.contains(&e.id))
            .collect())
    }
    async fn session_events(
        &self,
        session_id: Uuid,
        kinds: Option<Vec<ArchiveKind>>,
        after_id: i64,
        limit: i64,
    ) -> LaiResult<Vec<ArchiveEvent>> {
        Ok(self
            .read()
            .events
            .into_iter()
            .filter(|e| e.session_id == Some(session_id) && e.id > after_id)
            .filter(|e| kinds.as_ref().map_or(true, |k| k.contains(&e.kind)))
            .take(limit as usize)
            .collect())
    }
    async fn events_after(&self, after_id: i64, limit: i64) -> LaiResult<Vec<ArchiveEvent>> {
        Ok(self
            .read()
            .events
            .into_iter()
            .filter(|e| e.id > after_id)
            .take(limit as usize)
            .collect())
    }
    async fn event_by_uid(&self, event_uid: &str) -> LaiResult<Option<ArchiveEvent>> {
        Ok(self
            .read()
            .events
            .into_iter()
            .find(|e| e.event_uid == event_uid))
    }
    async fn search_archive(
        &self,
        text: &str,
        session_id: Option<Uuid>,
        _kinds: Option<Vec<ArchiveKind>>,
        limit: i64,
    ) -> LaiResult<Vec<(ArchiveEvent, f64)>> {
        Ok(self
            .read()
            .events
            .into_iter()
            .filter(|e| session_id.map_or(true, |s| e.session_id == Some(s)))
            .filter_map(|e| {
                let hits = term_hits(&normalize(&e.content), text);
                (hits > 0).then_some((e, hits as f64))
            })
            .take(limit as usize)
            .collect())
    }
    async fn get(&self, uid: Uuid) -> LaiResult<Option<MemoryRecord>> {
        Ok(self.read().row(uid).map(|r| r.rec.clone()))
    }
    async fn detail(&self, uid: Uuid) -> LaiResult<Option<MemoryDetail>> {
        let state = self.read();
        let Some(row) = state.row(uid) else {
            return Ok(None);
        };
        let mut links = Vec::new();
        for (from, to, relation, confidence) in &state.links {
            if *from == uid {
                links.push(MemoryLink {
                    other_uid: *to,
                    relation: *relation,
                    direction: "out".into(),
                    confidence: *confidence,
                });
            }
        }
        for (from, to, relation, confidence) in &state.links {
            if *to == uid {
                links.push(MemoryLink {
                    other_uid: *from,
                    relation: *relation,
                    direction: "in".into(),
                    confidence: *confidence,
                });
            }
        }
        Ok(Some(MemoryDetail {
            memory: row.rec.clone(),
            versions: row.versions.clone(),
            links,
        }))
    }
    async fn search_fts(&self, q: MemoryQuery, limit: i64) -> LaiResult<Vec<StoredFtsHit>> {
        let now = utc_now();
        let mut hits: Vec<StoredFtsHit> = self
            .read()
            .memories
            .iter()
            .filter(|r| filtered(&q, now, &r.rec))
            .filter_map(|r| {
                let n = term_hits(&r.content_norm, &q.text);
                (n > 0).then_some(StoredFtsHit {
                    uid: r.rec.uid,
                    bm25: -(n as f64),
                })
            })
            .collect();
        hits.sort_by(|a, b| a.bm25.partial_cmp(&b.bm25).unwrap());
        hits.truncate(limit as usize);
        Ok(hits)
    }
    async fn list_memories(&self, q: MemoryQuery, offset: i64) -> LaiResult<Vec<MemoryRecord>> {
        let now = utc_now();
        let mut out: Vec<MemoryRecord> = self
            .read()
            .memories
            .into_iter()
            .map(|r| r.rec)
            .filter(|r| filtered(&q, now, r))
            .collect();
        out.sort_by(|a, b| {
            b.importance
                .partial_cmp(&a.importance)
                .unwrap()
                .then(b.updated_at.cmp(&a.updated_at))
        });
        Ok(out
            .into_iter()
            .skip(offset as usize)
            .take(q.limit as usize)
            .collect())
    }
    async fn records(&self, uids: Vec<Uuid>) -> LaiResult<Vec<MemoryRecord>> {
        let state = self.read();
        Ok(uids
            .iter()
            .filter_map(|u| state.row(*u).map(|r| r.rec.clone()))
            .collect())
    }
    async fn touch(&self, uids: Vec<Uuid>) -> LaiResult<()> {
        let mut state = self.state.lock().unwrap();
        for uid in uids {
            if let Ok(row) = state.row_mut(uid) {
                row.rec.access_count += 1;
            }
        }
        Ok(())
    }
    async fn embeddings(&self, model: &str) -> LaiResult<Vec<(Uuid, Vec<u8>)>> {
        Ok(self
            .read()
            .embeddings
            .into_iter()
            .filter(|((_, m), _)| m == model)
            .map(|((uid, _), (blob, _))| (uid, blob))
            .collect())
    }
    async fn put_embedding(
        &self,
        uid: Uuid,
        model: &str,
        vector: Vec<u8>,
        dim: i64,
        _content: &str,
    ) -> LaiResult<()> {
        self.state
            .lock()
            .unwrap()
            .embeddings
            .insert((uid, model.to_string()), (vector, dim));
        Ok(())
    }
    async fn stats(&self) -> LaiResult<IndexMap<String, i64>> {
        let state = self.read();
        let mut out = IndexMap::new();
        out.insert("archive_events".into(), state.events.len() as i64);
        out.insert("memories".into(), state.memories.len() as i64);
        Ok(out)
    }
    async fn expire_working(&self) -> LaiResult<i64> {
        Ok(0)
    }
    async fn erase(
        &self,
        target: ErasureTarget,
        target_id: Option<String>,
        _requested_by: &str,
        _reason: Option<String>,
        _cutoff: Option<Timestamp>,
    ) -> LaiResult<ErasureReport> {
        let mut state = self.state.lock().unwrap();
        let before = state.memories.len();
        match target {
            ErasureTarget::Memory => {
                let uid = Uuid::parse_str(target_id.as_deref().unwrap_or_default()).unwrap();
                state.memories.retain(|r| r.rec.uid != uid);
            }
            _ => state.memories.clear(),
        }
        let mut removed = IndexMap::new();
        removed.insert("memories".into(), (before - state.memories.len()) as i64);
        Ok(ErasureReport {
            request_id: Uuid::new_v4(),
            target,
            removed,
        })
    }
    async fn rebuild_indexes(&self) -> LaiResult<(i64, i64)> {
        Ok((0, 0))
    }
}
