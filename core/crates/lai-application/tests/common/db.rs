//! One in-memory "database" that implements the chat, context and memory stores together, the way
//! the SQLite stores share one file: a chat message is archived (`item:<id>`) in the same
//! "transaction" as its transcript row, consolidation's memory transaction also writes the run's
//! summaries and stage, and summaries are visible only once their generation is closed.
//!
//! Full-text search is approximated with the same Korean index terms the SQLite store uses
//! (`text_search::index_terms`): a query word matches when every syllable bigram of its stem is an
//! index term of the text.

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use async_trait::async_trait;
use indexmap::IndexMap;
use uuid::Uuid;

use lai_contracts::base::{utc_now, JsonMap, JsonValue, Timestamp};
use lai_contracts::chat::{ChatRecord, ChatRole, ChatSessionInfo, ChatStore, MemoryStats};
use lai_contracts::components::context::{
    ConsolidationRunInfo, ConsolidationStage, ConsolidationTrigger, ContextStore, HandoffRecord,
    LiveItem, RunUpdate, SummaryRecord,
};
use lai_contracts::components::memory::*;
use lai_contracts::errors::{LaiError, LaiResult};
use lai_contracts::text_search::{index_terms, normalize, strip_particle};

// --------------------------------------------------------------------------- tables

#[derive(Clone)]
pub struct Row {
    pub rec: MemoryRecord,
    pub content_norm: String,
    pub versions: Vec<MemoryVersion>,
}

#[derive(Clone)]
pub struct SessionRow {
    pub id: Uuid,
    pub title: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub seq: u64,
    local_only: bool,
}

#[derive(Clone)]
pub struct ItemRow {
    pub id: i64,
    pub session_id: Uuid,
    pub role: ChatRole,
    pub content: String,
    pub token_count: i64,
    pub rolled_over: bool,
    pub created_at: Timestamp,
}

#[derive(Clone)]
pub struct StoredSummary {
    pub session_id: Uuid,
    pub generation: i64,
    pub content: String,
    pub token_count: i64,
    pub covers_to_item: i64,
    pub run_id: Uuid,
    pub created_at: Timestamp,
}

#[derive(Clone)]
pub struct StoredHandoff {
    pub session_id: Uuid,
    pub generation: i64,
    pub content: String,
    pub open_tasks: Vec<JsonValue>,
    pub run_id: Uuid,
    pub created_at: Timestamp,
}

#[derive(Clone, Default)]
pub struct DbState {
    pub events: Vec<ArchiveEvent>,
    pub memories: Vec<Row>,
    pub links: Vec<(Uuid, Uuid, LinkRelation, f64)>,
    pub embeddings: HashMap<(Uuid, String), (Vec<u8>, i64)>,
    pub sessions: Vec<SessionRow>,
    pub items: Vec<ItemRow>,
    /// (session, generation, active)
    pub generations: Vec<(Uuid, i64, bool)>,
    pub summaries: Vec<StoredSummary>,
    pub handoffs: Vec<StoredHandoff>,
    pub runs: Vec<ConsolidationRunInfo>,
    seq: u64,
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
        && q.tags.as_ref().map_or(true, |t| {
            t.is_empty() || t.iter().any(|tag| r.tags.contains(tag))
        })
        && r.valid_until.map_or(true, |v| v > now)
        && (r.kind != MemoryKind::Working
            || (q.session_id.is_some() && r.session_id == q.session_id)
            || (q.task_id.is_some() && r.task_id == q.task_id))
}

fn is_cjk(c: char) -> bool {
    matches!(c, '\u{ac00}'..='\u{d7a3}' | '\u{3131}'..='\u{318e}' | '\u{4e00}'..='\u{9fff}' | '\u{3040}'..='\u{30ff}')
}

fn bigrams(word: &str) -> Vec<String> {
    let chars: Vec<char> = word.chars().collect();
    if chars.len() < 2 {
        return vec![word.to_string()];
    }
    chars.windows(2).map(|w| w.iter().collect()).collect()
}

fn word_matches(word: &str, terms: &HashSet<String>) -> bool {
    if word.chars().any(is_cjk) {
        let stem = strip_particle(word);
        let all = |w: &str| bigrams(w).iter().all(|b| terms.contains(b));
        if stem == word {
            all(word)
        } else if stem.chars().count() == 1 {
            all(word) || terms.contains(&stem)
        } else {
            all(&stem)
        }
    } else if word.chars().count() >= 4 {
        terms.iter().any(|t| t.starts_with(word))
    } else {
        terms.contains(word)
    }
}

/// How many distinct query words match `text` (a stand-in for FTS5 + BM25).
pub fn term_hits(text: &str, query: &str) -> usize {
    let terms: HashSet<String> = index_terms(text).into_iter().collect();
    let words: HashSet<String> = normalize(query)
        .split_whitespace()
        .map(str::to_string)
        .collect();
    words.iter().filter(|w| word_matches(w, &terms)).count()
}

impl DbState {
    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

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

    fn archive(
        &mut self,
        events: Vec<NewArchiveEvent>,
        now: Timestamp,
    ) -> LaiResult<Vec<ArchiveEvent>> {
        let mut out = Vec::new();
        for ev in events {
            ev.validate()?;
            if let Some(existing) = self.events.iter().find(|e| e.event_uid == ev.event_uid) {
                out.push(existing.clone());
                continue;
            }
            let stored = ArchiveEvent {
                id: self.events.len() as i64 + 1,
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
                created_at: now,
            };
            self.events.push(stored.clone());
            out.push(stored);
        }
        Ok(out)
    }

    fn session_info(&self, id: Uuid) -> Option<ChatSessionInfo> {
        let s = self.sessions.iter().find(|s| s.id == id)?;
        Some(ChatSessionInfo {
            id: s.id,
            title: s.title.clone(),
            created_at: s.created_at,
            updated_at: s.updated_at,
            message_count: self.items.iter().filter(|i| i.session_id == id).count() as i64,
            local_only: s.local_only,
        })
    }

    fn active_generation(&mut self, session_id: Uuid) -> i64 {
        if let Some((_, g, _)) = self
            .generations
            .iter()
            .find(|(s, _, active)| *s == session_id && *active)
        {
            return *g;
        }
        let last = self
            .generations
            .iter()
            .filter(|(s, _, _)| *s == session_id)
            .map(|(_, g, _)| *g)
            .max()
            .unwrap_or(0);
        self.generations.push((session_id, last + 1, true));
        last + 1
    }

    fn closed(&self, session_id: Uuid, generation: i64) -> bool {
        self.generations
            .iter()
            .any(|(s, g, active)| *s == session_id && *g == generation && !*active)
    }

    fn run_mut(&mut self, run_id: Uuid) -> LaiResult<&mut ConsolidationRunInfo> {
        self.runs
            .iter_mut()
            .find(|r| r.id == run_id)
            .ok_or_else(|| LaiError::not_found("consolidation run not found"))
    }

    fn live(&self, session_id: Uuid, through: Option<i64>, chat_only: bool) -> Vec<LiveItem> {
        let _ = chat_only; // every item here is a user or assistant message
        self.items
            .iter()
            .filter(|i| i.session_id == session_id && !i.rolled_over)
            .filter(|i| through.map_or(true, |t| i.id <= t))
            .map(|i| LiveItem {
                id: i.id,
                role: i.role.as_str().into(),
                content: i.content.clone(),
                token_count: i.token_count,
            })
            .collect()
    }
}

// --------------------------------------------------------------------------- transaction

struct Tx {
    state: Mutex<DbState>,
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
        self.state.lock().unwrap().archive(events, self.now)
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
        DbState::add_sources(&mut row, new.sources, created_by, now);
        DbState::version_row(&mut row, created_by, reason, now);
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
            DbState::version_row(row, changed_by, reason, now);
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
        DbState::add_sources(state.row_mut(uid)?, sources, added_by, now);
        Ok(())
    }
    fn link(
        &self,
        from_uid: Uuid,
        to_uid: Uuid,
        relation: LinkRelation,
        confidence: f64,
        _by: &str,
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
    fn save_summaries(&self, s: ConsolidationSummaries) -> LaiResult<()> {
        let now = self.now;
        let mut state = self.state.lock().unwrap();
        // A retry of a failed run for the same generation replaces that run's (never used) summaries.
        state.summaries.retain(|x| {
            !(x.session_id == s.session_id && x.generation == s.generation && x.run_id != s.run_id)
        });
        state.handoffs.retain(|x| {
            !(x.session_id == s.session_id && x.generation == s.generation && x.run_id != s.run_id)
        });
        if !state.summaries.iter().any(|x| x.run_id == s.run_id) {
            state.summaries.push(StoredSummary {
                session_id: s.session_id,
                generation: s.generation,
                content: s.compact.clone(),
                token_count: s.compact_tokens,
                covers_to_item: s.covers_to_item,
                run_id: s.run_id,
                created_at: now,
            });
        }
        if !state.handoffs.iter().any(|x| x.run_id == s.run_id) {
            state.handoffs.push(StoredHandoff {
                session_id: s.session_id,
                generation: s.generation,
                content: s.handoff,
                open_tasks: s.open_tasks,
                run_id: s.run_id,
                created_at: now,
            });
        }
        Ok(())
    }
    fn set_run_stage(
        &self,
        run_id: Uuid,
        stage: &str,
        new_state: Option<JsonMap>,
    ) -> LaiResult<()> {
        let now = self.now;
        let mut state = self.state.lock().unwrap();
        let run = state.run_mut(run_id)?;
        run.stage = stage.parse().map_err(LaiError::validation)?;
        if let Some(s) = new_state {
            run.state = s;
        }
        run.updated_at = now;
        Ok(())
    }
}

// --------------------------------------------------------------------------- the database

#[derive(Default)]
pub struct FakeDb {
    pub state: Mutex<DbState>,
}

impl FakeDb {
    pub fn read(&self) -> DbState {
        self.state.lock().unwrap().clone()
    }

    fn with<T>(&self, f: impl FnOnce(&mut DbState) -> T) -> T {
        f(&mut self.state.lock().unwrap())
    }

    /// Every stored compact summary of a session (visible or not).
    pub fn summaries(&self, session_id: Uuid) -> Vec<StoredSummary> {
        self.read()
            .summaries
            .into_iter()
            .filter(|s| s.session_id == session_id)
            .collect()
    }
}

#[async_trait]
impl ChatStore for FakeDb {
    async fn create_session(&self, title: Option<String>) -> LaiResult<ChatSessionInfo> {
        let now = utc_now();
        let id = Uuid::new_v4();
        Ok(self.with(|s| {
            let seq = s.next_seq();
            s.sessions.push(SessionRow {
                id,
                title,
                created_at: now,
                updated_at: now,
                seq,
                local_only: false,
            });
            s.session_info(id).unwrap()
        }))
    }
    async fn session(&self, session_id: Uuid) -> LaiResult<Option<ChatSessionInfo>> {
        Ok(self.with(|s| s.session_info(session_id)))
    }
    async fn mark_local_only(&self, session_id: Uuid) -> LaiResult<()> {
        self.with(|s| {
            let session = s
                .sessions
                .iter_mut()
                .find(|r| r.id == session_id)
                .ok_or_else(|| LaiError::not_found("chat session not found"))?;
            session.local_only = true;
            Ok(())
        })
    }
    async fn set_auto_title(&self, session_id: Uuid, title: String) -> LaiResult<bool> {
        Ok(self.with(|s| {
            let row = s.sessions.iter_mut().find(|r| r.id == session_id);
            match row {
                Some(row) if row.title.is_none() => {
                    row.title = Some(title);
                    true
                }
                _ => false,
            }
        }))
    }
    async fn latest_session(&self) -> LaiResult<Option<ChatSessionInfo>> {
        Ok(self.with(|s| {
            let id = s.sessions.iter().max_by_key(|r| r.seq).map(|r| r.id)?;
            s.session_info(id)
        }))
    }
    async fn append(
        &self,
        session_id: Uuid,
        role: ChatRole,
        content: String,
        token_count: i64,
    ) -> LaiResult<ChatRecord> {
        let now = utc_now();
        self.with(|s| {
            let seq = s.next_seq();
            let Some(session) = s.sessions.iter_mut().find(|r| r.id == session_id) else {
                return Err(LaiError::not_found("chat session not found")
                    .detail("session_id", session_id.to_string()));
            };
            session.updated_at = now;
            session.seq = seq;
            let id = s.items.iter().map(|i| i.id).max().unwrap_or(0) + 1;
            s.items.push(ItemRow {
                id,
                session_id,
                role,
                content: content.clone(),
                token_count,
                rolled_over: false,
                created_at: now,
            });
            // The immutable raw archive receives the same message in the same transaction.
            let mut ev = NewArchiveEvent::new(
                format!("item:{id}"),
                ArchiveKind::Message,
                if role == ChatRole::User {
                    Trust::User
                } else {
                    Trust::Model
                },
                content.clone(),
            );
            ev.session_id = Some(session_id);
            ev.role = Some(role.as_str().into());
            ev.token_count = Some(token_count);
            s.archive(vec![ev], now)?;
            Ok(ChatRecord {
                id,
                session_id,
                role,
                content,
                created_at: now,
                token_count,
            })
        })
    }
    async fn history(
        &self,
        session_id: Uuid,
        limit: i64,
        live_only: bool,
    ) -> LaiResult<Vec<ChatRecord>> {
        Ok(self.with(|s| {
            let mut rows: Vec<ChatRecord> = s
                .items
                .iter()
                .filter(|i| i.session_id == session_id && (!live_only || !i.rolled_over))
                .rev()
                .take(limit as usize)
                .map(|i| ChatRecord {
                    id: i.id,
                    session_id,
                    role: i.role,
                    content: i.content.clone(),
                    created_at: i.created_at,
                    token_count: i.token_count,
                })
                .collect();
            rows.reverse();
            rows
        }))
    }
    async fn stats(&self) -> LaiResult<MemoryStats> {
        Ok(self.with(|s| MemoryStats {
            sessions: s.sessions.len() as i64,
            messages: s.items.len() as i64,
            database_bytes: 0,
            oldest_message_at: s.items.iter().map(|i| i.created_at).min(),
        }))
    }
    async fn set_token_counts(&self, counts: HashMap<i64, i64>) -> LaiResult<()> {
        self.with(|s| {
            for item in &mut s.items {
                if let Some(n) = counts.get(&item.id) {
                    item.token_count = *n;
                }
            }
        });
        Ok(())
    }
    async fn retire(&self, session_id: Uuid, up_to_item: i64) -> LaiResult<i64> {
        Ok(self.with(|s| {
            let mut n = 0;
            for item in &mut s.items {
                if item.session_id == session_id && item.id <= up_to_item && !item.rolled_over {
                    item.rolled_over = true;
                    n += 1;
                }
            }
            n
        }))
    }
    async fn sessions(&self, limit: i64) -> LaiResult<Vec<ChatSessionInfo>> {
        Ok(self.with(|s| {
            let mut rows: Vec<&SessionRow> = s.sessions.iter().collect();
            rows.sort_by_key(|r| std::cmp::Reverse(r.seq));
            rows.iter()
                .take(limit as usize)
                .filter_map(|r| s.session_info(r.id))
                .collect()
        }))
    }
    async fn rename_session(
        &self,
        session_id: Uuid,
        title: Option<String>,
    ) -> LaiResult<Option<ChatSessionInfo>> {
        Ok(self.with(|s| {
            let row = s.sessions.iter_mut().find(|r| r.id == session_id)?;
            row.title = title;
            s.session_info(session_id)
        }))
    }
}

#[async_trait]
impl ContextStore for FakeDb {
    async fn active_generation(&self, session_id: Uuid) -> LaiResult<i64> {
        self.with(|s| {
            if !s.sessions.iter().any(|r| r.id == session_id) {
                return Err(LaiError::not_found("chat session not found")
                    .detail("session_id", session_id.to_string()));
            }
            Ok(s.active_generation(session_id))
        })
    }
    async fn live_items(&self, session_id: Uuid) -> LaiResult<Vec<LiveItem>> {
        Ok(self.with(|s| s.live(session_id, None, true)))
    }
    async fn items_through(&self, session_id: Uuid, last_item: i64) -> LaiResult<Vec<LiveItem>> {
        Ok(self.with(|s| s.live(session_id, Some(last_item), false)))
    }
    async fn latest_summary(&self, session_id: Uuid) -> LaiResult<Option<SummaryRecord>> {
        Ok(self.with(|s| {
            s.summaries
                .iter()
                .filter(|x| x.session_id == session_id && s.closed(session_id, x.generation))
                .max_by_key(|x| x.generation)
                .map(|x| SummaryRecord {
                    generation: x.generation,
                    content: x.content.clone(),
                    token_count: x.token_count,
                    covers_to_item: x.covers_to_item,
                    created_at: x.created_at,
                })
        }))
    }
    async fn latest_handoff(&self, session_id: Uuid) -> LaiResult<Option<HandoffRecord>> {
        Ok(self.with(|s| {
            s.handoffs
                .iter()
                .filter(|x| x.session_id == session_id && s.closed(session_id, x.generation))
                .max_by_key(|x| x.generation)
                .map(|x| HandoffRecord {
                    generation: x.generation,
                    content: x.content.clone(),
                    open_tasks: x.open_tasks.clone(),
                    created_at: x.created_at,
                })
        }))
    }
    async fn run_summaries(
        &self,
        run_id: Uuid,
    ) -> LaiResult<(Option<SummaryRecord>, Option<HandoffRecord>)> {
        Ok(self.with(|s| {
            let summary = s
                .summaries
                .iter()
                .find(|x| x.run_id == run_id)
                .map(|x| SummaryRecord {
                    generation: x.generation,
                    content: x.content.clone(),
                    token_count: x.token_count,
                    covers_to_item: x.covers_to_item,
                    created_at: x.created_at,
                });
            let handoff = s
                .handoffs
                .iter()
                .find(|x| x.run_id == run_id)
                .map(|x| HandoffRecord {
                    generation: x.generation,
                    content: x.content.clone(),
                    open_tasks: x.open_tasks.clone(),
                    created_at: x.created_at,
                });
            (summary, handoff)
        }))
    }
    async fn open_run(&self, session_id: Uuid) -> LaiResult<Option<ConsolidationRunInfo>> {
        Ok(self.with(|s| {
            s.runs
                .iter()
                .find(|r| {
                    r.session_id == session_id
                        && !matches!(
                            r.stage,
                            ConsolidationStage::Completed | ConsolidationStage::Failed
                        )
                })
                .cloned()
        }))
    }
    async fn open_runs(&self) -> LaiResult<Vec<ConsolidationRunInfo>> {
        Ok(self.with(|s| {
            s.runs
                .iter()
                .filter(|r| {
                    !matches!(
                        r.stage,
                        ConsolidationStage::Completed | ConsolidationStage::Failed
                    )
                })
                .cloned()
                .collect()
        }))
    }
    async fn run(&self, run_id: Uuid) -> LaiResult<Option<ConsolidationRunInfo>> {
        Ok(self.with(|s| s.runs.iter().find(|r| r.id == run_id).cloned()))
    }
    async fn create_run(
        &self,
        session_id: Uuid,
        generation: i64,
        trigger: ConsolidationTrigger,
        retire_to_item: i64,
        tokens_before: i64,
    ) -> LaiResult<ConsolidationRunInfo> {
        let now = utc_now();
        self.with(|s| {
            let open = s.runs.iter().any(|r| {
                r.session_id == session_id
                    && !matches!(
                        r.stage,
                        ConsolidationStage::Completed | ConsolidationStage::Failed
                    )
            });
            if open {
                return Err(LaiError::storage(
                    "a consolidation run is already open for this session",
                ));
            }
            let run = ConsolidationRunInfo {
                id: Uuid::new_v4(),
                session_id,
                generation,
                trigger,
                stage: ConsolidationStage::Started,
                retire_to_item,
                tokens_before,
                tokens_after: None,
                state: JsonMap::new(),
                attempts: 0,
                error: None,
                created_at: now,
                updated_at: now,
            };
            s.runs.push(run.clone());
            Ok(run)
        })
    }
    async fn update_run(&self, run_id: Uuid, update: RunUpdate) -> LaiResult<ConsolidationRunInfo> {
        let now = utc_now();
        self.with(|s| {
            let run = s.run_mut(run_id)?;
            run.updated_at = now;
            if let Some(stage) = update.stage {
                run.stage = stage;
            }
            if let Some(state) = update.state {
                run.state = state;
            }
            if let Some(after) = update.tokens_after {
                run.tokens_after = Some(after);
            }
            if let Some(error) = update.error {
                run.error = Some(error.chars().take(2000).collect());
            }
            if update.attempt {
                run.attempts += 1;
            }
            Ok(run.clone())
        })
    }
    async fn complete_run(&self, run_id: Uuid) -> LaiResult<(i64, i64, i64)> {
        self.with(|s| {
            let run = s.run_mut(run_id)?.clone();
            if run.stage == ConsolidationStage::Completed {
                return Ok((0, run.generation, run.generation + 1));
            }
            if run.stage != ConsolidationStage::ContextVerified {
                return Err(
                    LaiError::storage("the replacement context was not verified")
                        .detail("stage", run.stage.as_str()),
                );
            }
            let mut retired = 0;
            for item in &mut s.items {
                if item.session_id == run.session_id
                    && item.id <= run.retire_to_item
                    && !item.rolled_over
                {
                    item.rolled_over = true;
                    retired += 1;
                }
            }
            for g in &mut s.generations {
                if g.0 == run.session_id && g.1 == run.generation && g.2 {
                    g.2 = false;
                }
            }
            let opened = s.active_generation(run.session_id);
            s.run_mut(run_id)?.stage = ConsolidationStage::Completed;
            Ok((retired, run.generation, opened))
        })
    }
    async fn fail_run(&self, run_id: Uuid, error: &str) -> LaiResult<()> {
        self.with(|s| {
            let run = s.run_mut(run_id)?;
            if run.stage != ConsolidationStage::Completed {
                run.stage = ConsolidationStage::Failed;
                run.error = Some(error.chars().take(2000).collect());
            }
            Ok(())
        })
    }
}

#[async_trait]
impl MemoryStore for FakeDb {
    async fn transact_boxed(&self, f: TxFn) -> LaiResult<Box<dyn Any + Send>> {
        let tx = Tx {
            state: Mutex::new(self.read()),
            now: utc_now(),
        };
        let result = f(&tx)?;
        *self.state.lock().unwrap() = tx.state.into_inner().unwrap();
        Ok(result)
    }
    async fn archive(&self, events: Vec<NewArchiveEvent>) -> LaiResult<Vec<ArchiveEvent>> {
        let now = utc_now();
        self.with(|s| s.archive(events, now))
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
        kinds: Option<Vec<ArchiveKind>>,
        limit: i64,
    ) -> LaiResult<Vec<(ArchiveEvent, f64)>> {
        let mut hits: Vec<(ArchiveEvent, f64)> = self
            .read()
            .events
            .into_iter()
            .filter(|e| session_id.map_or(true, |s| e.session_id == Some(s)))
            .filter(|e| kinds.as_ref().map_or(true, |k| k.contains(&e.kind)))
            .filter_map(|e| {
                let n = term_hits(&e.content, text);
                (n > 0).then_some((e, n as f64))
            })
            .collect();
        hits.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
        hits.truncate(limit as usize);
        Ok(hits)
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
                let n = term_hits(&r.rec.content, &q.text);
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
        self.with(|s| {
            for uid in uids {
                if let Ok(row) = s.row_mut(uid) {
                    row.rec.access_count += 1;
                }
            }
        });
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
        _sha: &str,
    ) -> LaiResult<()> {
        self.with(|s| s.embeddings.insert((uid, model.to_string()), (vector, dim)));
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
        cutoff: Option<Timestamp>,
    ) -> LaiResult<ErasureReport> {
        let mut removed = IndexMap::new();
        self.with(|s| match target {
            ErasureTarget::Retention => {
                let cutoff = cutoff.expect("retention needs a cutoff");
                let before = s.items.len();
                s.items.retain(|i| i.created_at >= cutoff);
                removed.insert("chat_messages".to_string(), (before - s.items.len()) as i64);
            }
            ErasureTarget::Memory => {
                let uid = Uuid::parse_str(target_id.as_deref().unwrap_or_default()).unwrap();
                let before = s.memories.len();
                s.memories.retain(|r| r.rec.uid != uid);
                removed.insert("memories".to_string(), (before - s.memories.len()) as i64);
            }
            _ => {
                removed.insert("memories".to_string(), s.memories.len() as i64);
                removed.insert("chat_messages".to_string(), s.items.len() as i64);
                s.memories.clear();
                s.items.clear();
            }
        });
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
