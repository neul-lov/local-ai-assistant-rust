//! Persistent long-term memory: contracts of the Memory Manager and its store.
//!
//! SQLite is the single source of truth (migration 0004). Three kinds of records are kept apart:
//!
//! * **Raw archive** (`archive_events`): immutable messages, tool calls, tool results, task events
//!   and snapshots, each with a trust level saying who produced it.
//! * **Long-term memories** (`memories`): structured semantic / episodic / procedural / relational /
//!   working memories with provenance, timestamps, confidence, importance, version history, status,
//!   tags and relationships.
//! * **Summaries** (`context_summaries`, `handoff_summaries`): model-written, never treated as facts.
//!
//! Nothing outside the Memory Manager writes these tables; the model only *proposes* memories
//! through validated tool calls, and what it proposes is checked against the archived source text.

use std::any::Any;

use async_trait::async_trait;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::base::{JsonMap, JsonValue, Timestamp};
use crate::errors::{LaiError, LaiResult};

crate::str_enum! {
    pub enum MemoryKind {
        /// Facts and preferences ("the user's favourite coffee is americano").
        Semantic = "semantic",
        /// Things that happened ("on 12 Dec the user asked for a trip plan").
        Episodic = "episodic",
        /// How the user wants things done ("answer in Korean, briefly").
        Procedural = "procedural",
        /// Relations between entities ("Minji is the user's sister").
        Relational = "relational",
        /// Scratch state of one session / task; expires.
        Working = "working",
    }
}

crate::str_enum! {
    pub enum MemoryStatus {
        /// Proposed, not verified: never presented as fact.
        Candidate = "candidate",
        /// Verified.
        Active = "active",
        /// Conflicts with another memory; needs the user.
        Disputed = "disputed",
        Superseded = "superseded",
        Retracted = "retracted",
    }
}

crate::str_enum! {
    pub enum Verification {
        /// Grounded in the user's own words.
        UserStated = "user_stated",
        /// The user confirmed it explicitly.
        UserConfirmed = "user_confirmed",
        /// Observed by the system itself (clock, task log).
        ToolObserved = "tool_observed",
        /// The model's guess.
        ModelInferred = "model_inferred",
        /// From documents / external content.
        UntrustedSource = "untrusted_source",
    }
}

pub const VERIFIED: &[Verification] = &[
    Verification::UserStated,
    Verification::UserConfirmed,
    Verification::ToolObserved,
];

impl Verification {
    pub fn is_verified(&self) -> bool {
        VERIFIED.contains(self)
    }
}

crate::str_enum! {
    pub enum Sensitivity {
        Normal = "normal",
        /// Contact details, birthdays, addresses.
        Personal = "personal",
        /// Health, finances, beliefs: never given to the agent by default.
        Sensitive = "sensitive",
    }
}

crate::str_enum! {
    pub enum Trust {
        User = "user",
        System = "system",
        Model = "model",
        Tool = "tool",
        Untrusted = "untrusted",
    }
}

crate::str_enum! {
    pub enum ArchiveKind {
        Message = "message",
        ToolCall = "tool_call",
        ToolResult = "tool_result",
        TaskEvent = "task_event",
        TaskSnapshot = "task_snapshot",
        Consolidation = "consolidation",
        Document = "document",
    }
}

crate::str_enum! {
    pub enum LinkRelation {
        RelatedTo = "related_to",
        Supports = "supports",
        Contradicts = "contradicts",
        DerivedFrom = "derived_from",
        About = "about",
        PartOf = "part_of",
        Supersedes = "supersedes",
    }
}

crate::str_enum! {
    pub enum PrincipalKind {
        /// The person, through the UI.
        User = "user",
        /// The model, through validated tool calls.
        Agent = "agent",
        /// The core itself (consolidation, task bookkeeping).
        System = "system",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Principal {
    pub kind: PrincipalKind,
    /// 1..=128 characters.
    pub name: String,
    #[serde(default)]
    pub session_id: Option<Uuid>,
    #[serde(default)]
    pub task_id: Option<Uuid>,
}

// --------------------------------------------------------------------------- validation helpers

fn char_len(text: &str) -> usize {
    text.chars().count()
}

fn check_len(field: &str, value: &str, min: usize, max: usize) -> LaiResult<()> {
    let n = char_len(value);
    if n < min {
        let plural = if min == 1 { "" } else { "s" };
        return Err(LaiError::validation(format!(
            "{field}: String should have at least {min} character{plural}"
        )));
    }
    if n > max {
        let plural = if max == 1 { "" } else { "s" };
        return Err(LaiError::validation(format!(
            "{field}: String should have at most {max} character{plural}"
        )));
    }
    Ok(())
}

fn check_unit(field: &str, value: f64) -> LaiResult<()> {
    if !(value <= 1.0) {
        return Err(LaiError::validation(format!(
            "{field}: Input should be less than or equal to 1"
        )));
    }
    if !(value >= 0.0) {
        return Err(LaiError::validation(format!(
            "{field}: Input should be greater than or equal to 0"
        )));
    }
    Ok(())
}

fn check_items<T>(field: &str, items: &[T], max: usize) -> LaiResult<()> {
    if items.len() > max {
        return Err(LaiError::validation(format!(
            "{field}: List should have at most {max} items after validation, not {}",
            items.len()
        )));
    }
    Ok(())
}

/// A memory tag: 1..=64 characters without whitespace or commas (`^[^\s,]+$`).
pub fn is_valid_tag(tag: &str) -> bool {
    let n = char_len(tag);
    (1..=64).contains(&n)
        && !tag
            .chars()
            .any(|c| c == ',' || crate::text_search::py_isspace(c))
}

fn check_tags(field: &str, tags: &[String], max: usize) -> LaiResult<()> {
    check_items(field, tags, max)?;
    match tags.iter().find(|t| !is_valid_tag(t)) {
        Some(bad) => Err(LaiError::validation(format!(
            "{field}: invalid tag {bad:?}"
        ))),
        None => Ok(()),
    }
}

// --------------------------------------------------------------------------- archive

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewArchiveEvent {
    /// 1..=200 characters.
    pub event_uid: String,
    #[serde(default)]
    pub session_id: Option<Uuid>,
    #[serde(default)]
    pub task_id: Option<Uuid>,
    pub kind: ArchiveKind,
    /// `system`, `user`, `assistant`, `tool` or `summary`.
    #[serde(default)]
    pub role: Option<String>,
    pub trust: Trust,
    /// At most 1 000 000 characters.
    pub content: String,
    #[serde(default)]
    pub metadata: JsonMap,
    #[serde(default)]
    pub token_count: Option<i64>,
}

pub const ARCHIVE_ROLES: &[&str] = &["system", "user", "assistant", "tool", "summary"];

impl NewArchiveEvent {
    pub fn new(
        event_uid: impl Into<String>,
        kind: ArchiveKind,
        trust: Trust,
        content: impl Into<String>,
    ) -> Self {
        Self {
            event_uid: event_uid.into(),
            session_id: None,
            task_id: None,
            kind,
            role: None,
            trust,
            content: content.into(),
            metadata: JsonMap::new(),
            token_count: None,
        }
    }

    pub fn validate(&self) -> LaiResult<()> {
        check_len("event_uid", &self.event_uid, 1, 200)?;
        if let Some(role) = &self.role {
            if !ARCHIVE_ROLES.contains(&role.as_str()) {
                return Err(LaiError::validation(
                    "role: String should match pattern '^(system|user|assistant|tool|summary)$'",
                ));
            }
        }
        check_len("content", &self.content, 0, 1_000_000)?;
        if self.token_count.is_some_and(|t| t < 0) {
            return Err(LaiError::validation(
                "token_count: Input should be greater than or equal to 0",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveEvent {
    pub id: i64,
    pub event_uid: String,
    pub session_id: Option<Uuid>,
    pub task_id: Option<Uuid>,
    pub kind: ArchiveKind,
    pub role: Option<String>,
    pub trust: Trust,
    pub content: String,
    pub metadata: JsonMap,
    pub token_count: Option<i64>,
    pub content_sha256: String,
    pub created_at: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveHit {
    pub event: ArchiveEvent,
    pub score: f64,
    pub snippet: String,
}

// --------------------------------------------------------------------------- memories

/// Grounding of a proposed memory: an archived event and the exact words it rests on.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRef {
    /// At least 1.
    #[serde(default)]
    pub archive_event_id: Option<i64>,
    #[serde(default)]
    pub memory_uid: Option<Uuid>,
    /// At most 2000 characters.
    #[serde(default)]
    pub excerpt: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkRef {
    pub memory_uid: Uuid,
    pub relation: LinkRelation,
}

fn d_confidence() -> f64 {
    0.7
}
fn d_importance() -> f64 {
    0.5
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryProposal {
    pub kind: MemoryKind,
    /// 1..=200 characters.
    pub subject: String,
    /// 1..=200 characters.
    #[serde(default)]
    pub predicate: Option<String>,
    /// At most 2000 characters.
    #[serde(default)]
    pub object: Option<String>,
    /// 1..=4000 characters.
    pub content: String,
    /// At most 16 tags.
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default = "d_confidence")]
    pub confidence: f64,
    #[serde(default = "d_importance")]
    pub importance: f64,
    /// At most 8.
    #[serde(default)]
    pub sources: Vec<SourceRef>,
    #[serde(default)]
    pub valid_until: Option<Timestamp>,
    #[serde(default)]
    pub session_id: Option<Uuid>,
    #[serde(default)]
    pub task_id: Option<Uuid>,
    /// At most 8.
    #[serde(default)]
    pub links: Vec<LinkRef>,
}

impl MemoryProposal {
    pub fn new(kind: MemoryKind, subject: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            kind,
            subject: subject.into(),
            predicate: None,
            object: None,
            content: content.into(),
            tags: Vec::new(),
            confidence: d_confidence(),
            importance: d_importance(),
            sources: Vec::new(),
            valid_until: None,
            session_id: None,
            task_id: None,
            links: Vec::new(),
        }
    }

    /// The field constraints Pydantic enforced (proposals also come from model tool calls).
    pub fn validate(&self) -> LaiResult<()> {
        check_len("subject", &self.subject, 1, 200)?;
        if let Some(p) = &self.predicate {
            check_len("predicate", p, 1, 200)?;
        }
        if let Some(o) = &self.object {
            check_len("object", o, 0, 2000)?;
        }
        check_len("content", &self.content, 1, 4000)?;
        check_tags("tags", &self.tags, 16)?;
        check_unit("confidence", self.confidence)?;
        check_unit("importance", self.importance)?;
        check_items("sources", &self.sources, 8)?;
        for source in &self.sources {
            if source.archive_event_id.is_some_and(|id| id < 1) {
                return Err(LaiError::validation(
                    "sources.archive_event_id: Input should be greater than or equal to 1",
                ));
            }
            check_len("sources.excerpt", &source.excerpt, 0, 2000)?;
        }
        check_items("links", &self.links, 8)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemorySource {
    pub archive_event_id: Option<i64>,
    pub memory_uid: Option<Uuid>,
    pub excerpt: String,
    pub trust: Trust,
    pub added_by: String,
    pub added_at: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryLink {
    pub other_uid: Uuid,
    pub relation: LinkRelation,
    /// `out` or `in`.
    pub direction: String,
    pub confidence: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryVersion {
    pub version: i64,
    pub content: String,
    pub object: Option<String>,
    pub status: MemoryStatus,
    pub verification: Verification,
    pub confidence: f64,
    pub importance: f64,
    pub changed_by: String,
    pub change_reason: String,
    pub changed_at: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryRecord {
    pub uid: Uuid,
    pub kind: MemoryKind,
    pub subject: String,
    pub predicate: Option<String>,
    pub object: Option<String>,
    pub content: String,
    pub status: MemoryStatus,
    pub verification: Verification,
    pub sensitivity: Sensitivity,
    pub confidence: f64,
    pub importance: f64,
    pub version: i64,
    pub tags: Vec<String>,
    pub session_id: Option<Uuid>,
    pub task_id: Option<Uuid>,
    pub superseded_by: Option<Uuid>,
    pub created_by: String,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub valid_until: Option<Timestamp>,
    pub last_accessed_at: Option<Timestamp>,
    pub access_count: i64,
    pub sources: Vec<MemorySource>,
    /// Came (also) from a local-only conversation or task: never part of a cloud prompt.
    /// Internal, not part of the IPC record.
    #[serde(default, skip_serializing)]
    pub local_only: bool,
}

impl MemoryRecord {
    /// May be shown to a cloud model: nothing personal, and not from a local-only conversation.
    pub fn cloud_safe(&self) -> bool {
        !self.local_only && self.sensitivity == Sensitivity::Normal
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryDetail {
    pub memory: MemoryRecord,
    pub versions: Vec<MemoryVersion>,
    pub links: Vec<MemoryLink>,
}

crate::str_enum! {
    pub enum WriteOutcome {
        Created = "created",
        /// Duplicate of an existing memory: sources/confidence added to it.
        Merged = "merged",
        /// New version of an existing memory (correction).
        Updated = "updated",
        /// Stored as disputed, linked to what it contradicts.
        Conflict = "conflict",
        Rejected = "rejected",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryWriteResult {
    pub outcome: WriteOutcome,
    pub memory: Option<MemoryRecord>,
    #[serde(default)]
    pub related: Vec<Uuid>,
    pub reason: String,
}

crate::str_enum! {
    pub enum RetrievalMethod {
        Fts = "fts",
        Vector = "vector",
        Hybrid = "hybrid",
    }
}

fn d_statuses() -> Vec<MemoryStatus> {
    vec![MemoryStatus::Active]
}
fn d_limit() -> i64 {
    10
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryQuery {
    /// At most 2000 characters.
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub kinds: Option<Vec<MemoryKind>>,
    #[serde(default = "d_statuses")]
    pub statuses: Vec<MemoryStatus>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    pub session_id: Option<Uuid>,
    #[serde(default)]
    pub task_id: Option<Uuid>,
    #[serde(default)]
    pub include_sensitive: bool,
    /// In [0, 1].
    #[serde(default)]
    pub min_confidence: f64,
    /// In [1, 100].
    #[serde(default = "d_limit")]
    pub limit: i64,
}

impl Default for MemoryQuery {
    fn default() -> Self {
        Self {
            text: String::new(),
            kinds: None,
            statuses: d_statuses(),
            tags: None,
            session_id: None,
            task_id: None,
            include_sensitive: false,
            min_confidence: 0.0,
            limit: d_limit(),
        }
    }
}

impl MemoryQuery {
    pub fn validate(&self) -> LaiResult<()> {
        check_len("text", &self.text, 0, 2000)?;
        if let Some(tags) = &self.tags {
            check_tags("tags", tags, usize::MAX)?;
        }
        check_unit("min_confidence", self.min_confidence)?;
        if self.limit > 100 {
            return Err(LaiError::validation(
                "limit: Input should be less than or equal to 100",
            ));
        }
        if self.limit < 1 {
            return Err(LaiError::validation(
                "limit: Input should be greater than or equal to 1",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryHit {
    pub memory: MemoryRecord,
    pub score: f64,
    pub snippet: String,
    pub method: RetrievalMethod,
}

crate::str_enum! {
    pub enum ErasureTarget {
        Memory = "memory",
        Session = "session",
        Event = "event",
        Task = "task",
        All = "all",
        Retention = "retention",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErasureReport {
    pub request_id: Uuid,
    pub target: ErasureTarget,
    pub removed: IndexMap<String, i64>,
}

// --------------------------------------------------------------------------- extension points

/// A (Korean-capable) sentence-embedding model (Phase 8.5: the local GGUF embedding worker).
/// FTS5 works without one; with one, memory search fuses FTS5 and vector ranks (RRF).
#[async_trait]
pub trait EmbeddingProvider: Send + Sync {
    /// The model's id: vectors are stored per model, so a different id means a re-embed.
    fn model_name(&self) -> String;
    fn dimensions(&self) -> usize;
    /// Embed documents (memory contents).
    async fn embed(&self, texts: Vec<String>) -> LaiResult<Vec<Vec<f64>>>;
    /// Embed a search query (instruction-tuned models such as Qwen3-Embedding prefix a task).
    async fn embed_query(&self, text: String) -> LaiResult<Vec<f64>> {
        let mut vectors = self.embed(vec![text]).await?;
        if vectors.len() != 1 {
            return Err(LaiError::internal(
                "the embedder returned the wrong number of vectors",
            ));
        }
        Ok(vectors.remove(0))
    }
    /// False while embeddings are switched off or no model is available: the manager then
    /// neither embeds nor searches by vector (FTS5 only).
    fn active(&self) -> bool {
        true
    }
}

#[async_trait]
pub trait Reranker: Send + Sync {
    async fn rerank(&self, query: &str, hits: Vec<MemoryHit>) -> LaiResult<Vec<MemoryHit>>;
}

// --------------------------------------------------------------------------- store port

crate::str_enum! {
    pub enum SourceKind {
        ArchiveEvent = "archive_event",
        Memory = "memory",
    }
}

/// A source after validation: its trust comes from the archived event, never from the proposer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedSource {
    pub kind: SourceKind,
    #[serde(default)]
    pub archive_event_id: Option<i64>,
    #[serde(default)]
    pub memory_uid: Option<Uuid>,
    #[serde(default)]
    pub excerpt: String,
    pub trust: Trust,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryInsert {
    pub uid: Uuid,
    pub kind: MemoryKind,
    pub subject: String,
    pub predicate: Option<String>,
    pub object: Option<String>,
    pub content: String,
    pub content_norm: String,
    pub status: MemoryStatus,
    pub verification: Verification,
    pub sensitivity: Sensitivity,
    /// In [0, 1].
    pub confidence: f64,
    /// In [0, 1].
    pub importance: f64,
    pub session_id: Option<Uuid>,
    pub task_id: Option<Uuid>,
    pub valid_until: Option<Timestamp>,
    pub tags: Vec<String>,
    /// At least one.
    pub sources: Vec<ResolvedSource>,
}

impl MemoryInsert {
    pub fn validate(&self) -> LaiResult<()> {
        check_unit("confidence", self.confidence)?;
        check_unit("importance", self.importance)?;
        if self.sources.is_empty() {
            return Err(LaiError::validation(
                "sources: List should have at least 1 item after validation, not 0",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryChanges {
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub content_norm: Option<String>,
    #[serde(default)]
    pub object: Option<String>,
    #[serde(default)]
    pub status: Option<MemoryStatus>,
    #[serde(default)]
    pub verification: Option<Verification>,
    #[serde(default)]
    pub sensitivity: Option<Sensitivity>,
    #[serde(default)]
    pub confidence: Option<f64>,
    #[serde(default)]
    pub importance: Option<f64>,
    #[serde(default)]
    pub superseded_by: Option<Uuid>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
}

impl MemoryChanges {
    pub fn validate(&self) -> LaiResult<()> {
        if let Some(c) = self.confidence {
            check_unit("confidence", c)?;
        }
        if let Some(i) = self.importance {
            check_unit("importance", i)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsolidationSummaries {
    pub run_id: Uuid,
    pub session_id: Uuid,
    /// At least 1.
    pub generation: i64,
    pub compact: String,
    pub compact_tokens: i64,
    pub covers_to_item: i64,
    pub handoff: String,
    pub open_tasks: Vec<JsonValue>,
    pub model_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredFtsHit {
    pub uid: Uuid,
    pub bm25: f64,
}

/// Synchronous operations inside ONE SQLite transaction (run on the database thread).
///
/// The Memory Manager's policy runs against this port so that reading duplicates/conflicts and
/// writing the decision are atomic.
pub trait MemoryTx {
    fn now(&self) -> Timestamp;
    fn event(&self, event_id: i64) -> LaiResult<Option<ArchiveEvent>>;
    fn archive(&self, events: Vec<NewArchiveEvent>) -> LaiResult<Vec<ArchiveEvent>>;
    fn memory(&self, uid: Uuid) -> LaiResult<Option<MemoryRecord>>;
    /// Live (candidate/active/disputed) memories with the same slot or the same normalized text.
    fn related_candidates(
        &self,
        subject: &str,
        predicate: Option<&str>,
        content_norm: &str,
        kind: MemoryKind,
    ) -> LaiResult<Vec<MemoryRecord>>;
    fn insert_memory(
        &self,
        new: MemoryInsert,
        created_by: &str,
        reason: &str,
    ) -> LaiResult<MemoryRecord>;
    /// Apply `changes`; a change of content/object/status/verification adds a version.
    fn update_memory(
        &self,
        uid: Uuid,
        changes: MemoryChanges,
        changed_by: &str,
        reason: &str,
    ) -> LaiResult<MemoryRecord>;
    fn add_sources(&self, uid: Uuid, sources: Vec<ResolvedSource>, added_by: &str)
        -> LaiResult<()>;
    fn link(
        &self,
        from_uid: Uuid,
        to_uid: Uuid,
        relation: LinkRelation,
        confidence: f64,
        created_by: &str,
    ) -> LaiResult<()>;
    /// Insert the compact and handoff summaries of a consolidation run (idempotent by run id).
    fn save_summaries(&self, summaries: ConsolidationSummaries) -> LaiResult<()>;
    fn set_run_stage(&self, run_id: Uuid, stage: &str, state: Option<JsonMap>) -> LaiResult<()>;
}

/// A type-erased transaction body (see [`transact`]).
pub type TxFn = Box<dyn FnOnce(&dyn MemoryTx) -> LaiResult<Box<dyn Any + Send>> + Send>;

/// The dot product of a stored vector (little-endian `f32`s) and `query`; `None` when they differ in
/// size.
pub fn dot_f32_le(blob: &[u8], query: &[f64]) -> Option<f64> {
    if blob.len() != query.len() * 4 {
        return None;
    }
    // Eight running sums, so that the compiler can use vector instructions.
    const LANES: usize = 8;
    let value = |b: &[u8]| f64::from(f32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let mut sums = [0.0_f64; LANES];
    let (mut stored, mut wanted) = (blob.chunks_exact(4 * LANES), query.chunks_exact(LANES));
    for (b, q) in stored.by_ref().zip(wanted.by_ref()) {
        for lane in 0..LANES {
            sums[lane] += value(&b[lane * 4..lane * 4 + 4]) * q[lane];
        }
    }
    let rest = stored.remainder().chunks_exact(4).zip(wanted.remainder());
    Some(sums.iter().sum::<f64>() + rest.map(|(b, q)| value(b) * q).sum::<f64>())
}

/// The `limit` best of `scored`, best first; equal scores in descending id order.
pub fn best_first(mut scored: Vec<(f64, Uuid)>, limit: usize) -> Vec<Uuid> {
    let order = |a: &(f64, Uuid), b: &(f64, Uuid)| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(b.1.cmp(&a.1))
    };
    if limit == 0 {
        return Vec::new();
    }
    if scored.len() > limit {
        scored.select_nth_unstable_by(limit - 1, order);
        scored.truncate(limit);
    }
    scored.sort_unstable_by(order);
    scored.into_iter().map(|(_, uid)| uid).collect()
}

/// Persistence port of the Memory Manager (implemented by the SQLite memory store).
#[async_trait]
pub trait MemoryStore: Send + Sync {
    /// Run `f` inside one transaction on the database thread (use the typed [`transact`]).
    async fn transact_boxed(&self, f: TxFn) -> LaiResult<Box<dyn Any + Send>>;
    async fn archive(&self, events: Vec<NewArchiveEvent>) -> LaiResult<Vec<ArchiveEvent>>;
    async fn events(&self, ids: Vec<i64>) -> LaiResult<Vec<ArchiveEvent>>;
    /// Python defaults: `kinds = None`, `after_id = 0`, `limit = 500`.
    async fn session_events(
        &self,
        session_id: Uuid,
        kinds: Option<Vec<ArchiveKind>>,
        after_id: i64,
        limit: i64,
    ) -> LaiResult<Vec<ArchiveEvent>>;
    /// Python default: `limit = 1000`.
    async fn events_after(&self, after_id: i64, limit: i64) -> LaiResult<Vec<ArchiveEvent>>;
    async fn event_by_uid(&self, event_uid: &str) -> LaiResult<Option<ArchiveEvent>>;
    /// Python default: `limit = 10`.
    async fn search_archive(
        &self,
        text: &str,
        session_id: Option<Uuid>,
        kinds: Option<Vec<ArchiveKind>>,
        limit: i64,
    ) -> LaiResult<Vec<(ArchiveEvent, f64)>>;
    /// Whether any of these events belongs to a local-only conversation or task. A store that
    /// cannot tell says yes, so nothing leaves the Mac by mistake.
    async fn any_local_only(&self, _event_ids: Vec<i64>) -> LaiResult<bool> {
        Ok(true)
    }
    async fn get(&self, uid: Uuid) -> LaiResult<Option<MemoryRecord>>;
    async fn detail(&self, uid: Uuid) -> LaiResult<Option<MemoryDetail>>;
    async fn search_fts(&self, q: MemoryQuery, limit: i64) -> LaiResult<Vec<StoredFtsHit>>;
    async fn list_memories(&self, q: MemoryQuery, offset: i64) -> LaiResult<Vec<MemoryRecord>>;
    async fn records(&self, uids: Vec<Uuid>) -> LaiResult<Vec<MemoryRecord>>;
    async fn touch(&self, uids: Vec<Uuid>) -> LaiResult<()>;
    async fn embeddings(&self, model: &str) -> LaiResult<Vec<(Uuid, Vec<u8>)>>;
    /// Whether a memory in one of `statuses` has a vector of `model`: if none has, there is nothing to
    /// compare a question with, and the embedding model need not be loaded for it.
    async fn has_embeddings(&self, model: &str, _statuses: Vec<MemoryStatus>) -> LaiResult<bool> {
        Ok(!self.embeddings(model).await?.is_empty())
    }
    /// The memories whose vectors of `model` are nearest to the unit vector `query`, best first (at
    /// most `limit`). Vectors of another size are skipped. A store that can score vectors where they
    /// lie should do so: copying them all out for every question is what makes this slow.
    async fn nearest(&self, model: &str, query: Vec<f64>, limit: usize) -> LaiResult<Vec<Uuid>> {
        let all = self.embeddings(model).await?;
        let scored = all
            .iter()
            .filter_map(|(uid, blob)| Some((dot_f32_le(blob, &query)?, *uid)))
            .collect();
        Ok(best_first(scored, limit))
    }
    async fn put_embedding(
        &self,
        uid: Uuid,
        model: &str,
        vector: Vec<u8>,
        dim: i64,
        content_sha256: &str,
    ) -> LaiResult<()>;
    async fn stats(&self) -> LaiResult<IndexMap<String, i64>>;
    async fn expire_working(&self) -> LaiResult<i64>;
    async fn erase(
        &self,
        target: ErasureTarget,
        target_id: Option<String>,
        requested_by: &str,
        reason: Option<String>,
        cutoff: Option<Timestamp>,
    ) -> LaiResult<ErasureReport>;
    async fn rebuild_indexes(&self) -> LaiResult<(i64, i64)>;
}

/// Typed `MemoryStore.transact(fn)`: run `f` inside one transaction and return its result.
pub async fn transact<S, T, F>(store: &S, f: F) -> LaiResult<T>
where
    S: MemoryStore + ?Sized,
    T: Send + 'static,
    F: FnOnce(&dyn MemoryTx) -> LaiResult<T> + Send + 'static,
{
    let boxed: TxFn = Box::new(move |tx| f(tx).map(|value| Box::new(value) as Box<dyn Any + Send>));
    let result = store.transact_boxed(boxed).await?;
    result
        .downcast::<T>()
        .map(|value| *value)
        .map_err(|_| LaiError::internal("transaction returned an unexpected type"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_follow_the_pattern() {
        assert!(is_valid_tag("커피"));
        assert!(!is_valid_tag(""));
        assert!(!is_valid_tag("a b"));
        assert!(!is_valid_tag("a,b"));
        assert!(!is_valid_tag(&"x".repeat(65)));
    }

    #[test]
    fn proposal_defaults_and_limits() {
        let p: MemoryProposal = serde_json::from_str(
            r#"{"kind":"semantic","subject":"user","content":"likes coffee"}"#,
        )
        .unwrap();
        assert_eq!(p.confidence, 0.7);
        assert_eq!(p.importance, 0.5);
        assert!(p.validate().is_ok());
        let mut bad = p.clone();
        bad.confidence = 1.5;
        assert!(bad.validate().is_err());
        let q: MemoryQuery = serde_json::from_str("{}").unwrap();
        assert_eq!(q.statuses, vec![MemoryStatus::Active]);
        assert_eq!(q.limit, 10);
    }
}
