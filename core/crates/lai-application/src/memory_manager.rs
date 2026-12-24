//! Memory Manager: the only way anything reads or writes long-term memory.
//!
//! Every write goes through one pipeline, inside one store transaction:
//!
//! 1. **Content checks**: secrets are refused outright; sensitivity is classified; instruction-like
//!    text from anything but the user is refused.
//! 2. **Access control**: the user may do everything; the agent may only *propose* memories grounded
//!    in archived text, and never deletes, verifies or edits; the system writes only from archived
//!    sources.
//! 3. **Source validation**: each cited excerpt must occur verbatim in the archived event it cites.
//! 4. **Verification**: decided here, independently of the model.
//! 5. **Dedup / conflict**: same text or same slot value merges; same slot, different value either
//!    corrects (user) or is stored as `disputed`.
//!
//! Rust differences: the policy (`write_in_tx` and its helpers) is made of associated functions
//! that take no `&self`, because a transaction body must be `'static` (it runs on the database
//! thread); `check` returns `LaiResult<Option<String>>`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use lai_contracts::audit::{AuditEvent, AuditOutcome, AuditSink};
use lai_contracts::base::{utc_now, JsonMap, JsonValue, Timestamp};
use lai_contracts::components::embeddings::content_sha256;
use lai_contracts::components::memory::{
    transact, ArchiveEvent, ArchiveKind, EmbeddingProvider, ErasureReport, ErasureTarget,
    LinkRelation, MemoryChanges, MemoryDetail, MemoryHit, MemoryInsert, MemoryKind, MemoryProposal,
    MemoryQuery, MemoryRecord, MemoryStatus, MemoryStore, MemoryTx, MemoryWriteResult,
    NewArchiveEvent, Principal, PrincipalKind, Reranker, ResolvedSource, RetrievalMethod,
    Sensitivity, SourceKind, Trust, Verification, WriteOutcome,
};
use lai_contracts::errors::{LaiError, LaiResult};
use lai_contracts::text_search::{normalize, normalize_value, shared_terms};
use uuid::Uuid;

use crate::content_safety::{classify_sensitivity, find_secret, looks_like_instruction};
use crate::util::{round_to, truncate_chars};

const LIVE_STATUSES: [MemoryStatus; 3] = [
    MemoryStatus::Candidate,
    MemoryStatus::Active,
    MemoryStatus::Disputed,
];
const RRF_K: f64 = 60.0;
/// At most this many pool-sized chunks of the vector ranking are read per search.
const VECTOR_CHUNKS_MAX: usize = 8;

fn trust_of_verification(v: Verification) -> Trust {
    match v {
        Verification::UserStated | Verification::UserConfirmed => Trust::User,
        Verification::ToolObserved => Trust::System,
        Verification::ModelInferred => Trust::Model,
        Verification::UntrustedSource => Trust::Untrusted,
    }
}

fn is_live(status: MemoryStatus) -> bool {
    LIVE_STATUSES.contains(&status)
}

fn user_says(v: Verification) -> bool {
    matches!(v, Verification::UserStated | Verification::UserConfirmed)
}

fn contains(haystack: &str, needle: &str) -> bool {
    !needle.is_empty() && normalize(haystack).contains(&normalize(needle))
}

/// Independent evidence: 1 - (1-a)(1-b), kept below certainty.
fn combine(a: f64, b: f64) -> f64 {
    (1.0 - (1.0 - a) * (1.0 - b)).min(0.99)
}

fn casefold_tags<'a>(tags: impl IntoIterator<Item = &'a String>) -> Vec<String> {
    tags.into_iter()
        .map(|t| caseless::default_case_fold_str(t))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Why a proposal was not written (Python: `MemoryRejected`), or a real error from the store.
enum Reject {
    Rejected(String),
    Error(LaiError),
}

impl From<LaiError> for Reject {
    fn from(err: LaiError) -> Self {
        Reject::Error(err)
    }
}

fn rejected(reason: impl Into<String>) -> Reject {
    Reject::Rejected(reason.into())
}

struct Validated {
    insert: MemoryInsert,
    links: Vec<(Uuid, LinkRelation)>,
    principal: Principal,
}

pub type AgentReadsSensitive = Arc<dyn Fn() -> bool + Send + Sync>;

pub struct MemoryManager {
    store: Arc<dyn MemoryStore>,
    audit: Arc<dyn AuditSink>,
    agent_reads_sensitive: AgentReadsSensitive,
    embedder: Option<Arc<dyn EmbeddingProvider>>,
    reranker: Option<Arc<dyn Reranker>>,
    on_erase: Option<Arc<dyn Fn() + Send + Sync>>,
    last_query: Mutex<Option<EmbeddedQuery>>,
}

/// The question embedded last: (model, hash of the text) and its unit vector.
type EmbeddedQuery = ((String, String), Vec<f64>);

/// Sensitivity of `current` once `changes` are applied. It reads the whole memory, not only what was
/// edited: a new value alone ("one a day") says nothing about what the memory is about.
fn sensitivity_after(current: &MemoryRecord, changes: &MemoryChanges) -> Sensitivity {
    let text = [
        Some(current.subject.as_str()),
        current.predicate.as_deref(),
        changes.object.as_deref().or(current.object.as_deref()),
        Some(changes.content.as_deref().unwrap_or(&current.content)),
    ]
    .into_iter()
    .flatten()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join(" ");
    classify_sensitivity(&text)
}

impl MemoryManager {
    pub fn new(store: Arc<dyn MemoryStore>, audit: Arc<dyn AuditSink>) -> Self {
        Self {
            store,
            audit,
            agent_reads_sensitive: Arc::new(|| false),
            embedder: None,
            reranker: None,
            on_erase: None,
            last_query: Mutex::new(None),
        }
    }

    /// Called after something was deleted, for copies kept outside the database.
    pub fn with_on_erase(mut self, f: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.on_erase = Some(f);
        self
    }

    pub fn with_agent_reads_sensitive(mut self, f: AgentReadsSensitive) -> Self {
        self.agent_reads_sensitive = f;
        self
    }

    pub fn with_embedder(mut self, embedder: Arc<dyn EmbeddingProvider>) -> Self {
        self.embedder = Some(embedder);
        self
    }

    pub fn with_reranker(mut self, reranker: Arc<dyn Reranker>) -> Self {
        self.reranker = Some(reranker);
        self
    }

    pub fn store(&self) -> &Arc<dyn MemoryStore> {
        &self.store
    }

    // ================================================================== archive

    /// Append raw events (idempotent by `event_uid`).
    pub async fn archive(&self, events: Vec<NewArchiveEvent>) -> LaiResult<Vec<ArchiveEvent>> {
        self.store.archive(events).await
    }

    /// Python defaults: `kinds=None, after_id=0, limit=500`.
    pub async fn session_events(
        &self,
        session_id: Uuid,
        kinds: Option<Vec<ArchiveKind>>,
        after_id: i64,
        limit: i64,
    ) -> LaiResult<Vec<ArchiveEvent>> {
        self.store
            .session_events(session_id, kinds, after_id, limit)
            .await
    }

    /// Python defaults: `session_id=None, limit=10`.
    pub async fn search_archive(
        &self,
        text: &str,
        principal: &Principal,
        session_id: Option<Uuid>,
        limit: i64,
    ) -> LaiResult<Vec<(ArchiveEvent, f64)>> {
        let mut session_id = session_id;
        if principal.kind == PrincipalKind::Agent && session_id.is_none() {
            // The agent searches the conversation it works in, not every conversation ever held.
            session_id = principal.session_id;
        }
        self.store
            .search_archive(text, session_id, None, limit)
            .await
    }

    /// Whether any of these archived events belongs to a local-only conversation or task.
    pub async fn any_local_only(&self, event_ids: Vec<i64>) -> LaiResult<bool> {
        if event_ids.is_empty() {
            return Ok(false);
        }
        self.store.any_local_only(event_ids).await
    }

    // ================================================================== validation

    fn resolve(
        tx: &dyn MemoryTx,
        proposal: &MemoryProposal,
        principal: &Principal,
    ) -> Result<Validated, Reject> {
        let texts = [
            Some(proposal.subject.as_str()),
            proposal.predicate.as_deref(),
            proposal.object.as_deref(),
            Some(proposal.content.as_str()),
        ]
        .into_iter()
        .flatten()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
        if let Some(secret) = find_secret(&texts) {
            return Err(rejected(format!(
                "contains a secret ({secret}); secrets are never stored in memory"
            )));
        }

        let (mut session_id, mut task_id) = (proposal.session_id, proposal.task_id);
        if principal.kind == PrincipalKind::Agent {
            if proposal.kind == MemoryKind::Working {
                session_id = principal.session_id;
                task_id = principal.task_id;
                if session_id.is_none() && task_id.is_none() {
                    return Err(rejected("working memory needs a session or task"));
                }
            } else if !(session_id.is_none() || session_id == principal.session_id)
                || !(task_id.is_none() || task_id == principal.task_id)
            {
                return Err(rejected(
                    "the agent can only write memories of its own session / task",
                ));
            }
            session_id = session_id.or(principal.session_id);
            task_id = task_id.or(principal.task_id);
        }

        let mut sources: Vec<ResolvedSource> = Vec::new();
        if proposal.sources.is_empty() {
            if principal.kind != PrincipalKind::User {
                return Err(rejected(
                    "a memory proposed by the agent or the system must cite its source",
                ));
            }
            // The user's own entry is archived and becomes the source.
            let content = match &proposal.object {
                Some(object) if !object.is_empty() => format!("{}\n{}", proposal.content, object),
                _ => proposal.content.clone(),
            };
            let mut metadata = JsonMap::new();
            metadata.insert("via".into(), JsonValue::from("memory.remember"));
            metadata.insert("principal".into(), JsonValue::from(principal.name.clone()));
            let mut event = NewArchiveEvent::new(
                format!("input:{}", Uuid::new_v4()),
                ArchiveKind::Message,
                Trust::User,
                content,
            );
            event.session_id = session_id;
            event.task_id = task_id;
            event.role = Some("user".into());
            event.metadata = metadata;
            let user_event = tx
                .archive(vec![event])?
                .into_iter()
                .next()
                .ok_or_else(|| LaiError::internal("the archive returned no event"))?;
            sources.push(ResolvedSource {
                kind: SourceKind::ArchiveEvent,
                archive_event_id: Some(user_event.id),
                memory_uid: None,
                excerpt: user_event.content.clone(),
                trust: Trust::User,
            });
        }
        for source_ref in &proposal.sources {
            if let Some(event_id) = source_ref.archive_event_id {
                let Some(event) = tx.event(event_id)? else {
                    return Err(rejected(format!("source event {event_id} does not exist")));
                };
                if principal.kind == PrincipalKind::Agent
                    && !(event.session_id.is_none() || event.session_id == principal.session_id)
                    && (event.task_id.is_none() || event.task_id != principal.task_id)
                {
                    return Err(rejected(
                        "the agent can only cite events of its own session / task",
                    ));
                }
                let excerpt = source_ref.excerpt.trim().to_string();
                if principal.kind != PrincipalKind::User {
                    if excerpt.chars().count() < 2 {
                        return Err(rejected("the cited excerpt is empty"));
                    }
                    if !contains(&event.content, &excerpt) {
                        return Err(rejected(format!(
                            "the cited excerpt does not occur in source event {} (unsupported claim)",
                            event.id
                        )));
                    }
                }
                let excerpt = if excerpt.is_empty() {
                    truncate_chars(&event.content, 2000)
                } else {
                    excerpt
                };
                sources.push(ResolvedSource {
                    kind: SourceKind::ArchiveEvent,
                    archive_event_id: Some(event.id),
                    memory_uid: None,
                    excerpt,
                    trust: event.trust,
                });
            } else if let Some(memory_uid) = source_ref.memory_uid {
                let Some(source_memory) = tx.memory(memory_uid)? else {
                    return Err(rejected(format!(
                        "source memory {memory_uid} does not exist"
                    )));
                };
                sources.push(ResolvedSource {
                    kind: SourceKind::Memory,
                    archive_event_id: None,
                    memory_uid: Some(source_memory.uid),
                    excerpt: truncate_chars(&source_memory.content, 2000),
                    trust: trust_of_verification(source_memory.verification),
                });
            } else {
                return Err(rejected("a source must name an archived event or a memory"));
            }
        }

        let verification = Self::verification(proposal, principal, &sources);
        if looks_like_instruction(&texts) && !user_says(verification) {
            return Err(rejected(
                "instruction-like text from a non-user source is never stored as memory",
            ));
        }
        if proposal.kind == MemoryKind::Procedural && !user_says(verification) {
            return Err(rejected(
                "procedural memories (how to act) must come from the user's own words",
            ));
        }

        let confidence = if principal.kind == PrincipalKind::User {
            1.0
        } else if matches!(
            verification,
            Verification::UserStated | Verification::ToolObserved
        ) {
            proposal.confidence.min(0.95).max(0.8)
        } else if verification == Verification::ModelInferred {
            proposal.confidence.min(0.6)
        } else {
            proposal.confidence.min(0.3)
        };
        let mut valid_until = proposal.valid_until;
        if proposal.kind == MemoryKind::Working && valid_until.is_none() {
            valid_until = Some(utc_now().plus_seconds(86_400.0));
        }
        let subject_norm = normalize(&proposal.subject);
        let insert = MemoryInsert {
            uid: Uuid::new_v4(),
            kind: proposal.kind,
            subject: if subject_norm.is_empty() {
                proposal.subject.trim().to_string()
            } else {
                subject_norm
            },
            predicate: proposal
                .predicate
                .as_deref()
                .filter(|p| !p.is_empty())
                .map(normalize),
            object: proposal
                .object
                .as_deref()
                .filter(|o| !o.is_empty())
                .map(|o| o.trim().to_string()),
            content: proposal.content.trim().to_string(),
            content_norm: normalize(&proposal.content),
            status: if verification.is_verified() {
                MemoryStatus::Active
            } else {
                MemoryStatus::Candidate
            },
            verification,
            sensitivity: classify_sensitivity(&texts),
            confidence,
            importance: proposal.importance,
            session_id,
            task_id,
            valid_until,
            tags: casefold_tags(&proposal.tags),
            sources,
        };
        let mut links = Vec::new();
        for link in &proposal.links {
            if tx.memory(link.memory_uid)?.is_none() {
                return Err(rejected(format!(
                    "linked memory {} does not exist",
                    link.memory_uid
                )));
            }
            links.push((link.memory_uid, link.relation));
        }
        Ok(Validated {
            insert,
            links,
            principal: principal.clone(),
        })
    }

    fn verification(
        proposal: &MemoryProposal,
        principal: &Principal,
        sources: &[ResolvedSource],
    ) -> Verification {
        if principal.kind == PrincipalKind::User {
            return Verification::UserStated;
        }
        let trusts: HashSet<Trust> = sources.iter().map(|s| s.trust).collect();
        if trusts.contains(&Trust::Untrusted) {
            return Verification::UntrustedSource;
        }
        let subset = |allowed: &[Trust]| trusts.iter().all(|t| allowed.contains(t));
        let user_excerpts: Vec<&str> = sources
            .iter()
            .filter(|s| s.trust == Trust::User)
            .map(|s| s.excerpt.as_str())
            .collect();
        if !user_excerpts.is_empty() && subset(&[Trust::User, Trust::System]) {
            let joined = user_excerpts.join(" ");
            let grounded = match proposal.object.as_deref().filter(|v| !v.is_empty()) {
                Some(value) => contains(&joined, &normalize_value(value)),
                None => shared_terms(&proposal.content, &joined) >= 0.5,
            };
            return if grounded {
                Verification::UserStated
            } else {
                Verification::ModelInferred
            };
        }
        let system = principal.kind == PrincipalKind::System;
        if system && !trusts.is_empty() && subset(&[Trust::System]) {
            return Verification::ToolObserved;
        }
        if system && subset(&[Trust::System, Trust::Tool]) {
            return Verification::ToolObserved;
        }
        Verification::ModelInferred
    }

    // ================================================================== decision

    fn decide(tx: &dyn MemoryTx, v: Validated, reason: &str) -> LaiResult<MemoryWriteResult> {
        let new = v.insert;
        let actor = v.principal.name.as_str();
        let is_user = v.principal.kind == PrincipalKind::User;
        let related: Vec<MemoryRecord> = tx
            .related_candidates(
                &new.subject,
                new.predicate.as_deref(),
                &new.content_norm,
                new.kind,
            )?
            .into_iter()
            .filter(|r| {
                r.kind == new.kind || (new.predicate.is_some() && r.predicate == new.predicate)
            })
            .collect();
        let same_slot: Vec<MemoryRecord> = related
            .iter()
            .filter(|r| {
                new.predicate.is_some() && r.subject == new.subject && r.predicate == new.predicate
            })
            .cloned()
            .collect();
        let same_slot_uids: HashSet<Uuid> = same_slot.iter().map(|r| r.uid).collect();
        let new_value = new
            .object
            .as_deref()
            .filter(|o| !o.is_empty())
            .map(normalize_value);
        let duplicates: Vec<&MemoryRecord> = related
            .iter()
            .filter(|r| {
                normalize(&r.content) == new.content_norm
                    || (new_value.is_some()
                        && same_slot_uids.contains(&r.uid)
                        && r.object.as_deref().map(normalize_value) == new_value)
            })
            .collect();
        if !duplicates.is_empty() {
            // sorted(key=(verified, confidence), reverse=True)[0]: the first of the best.
            let mut target = duplicates[0];
            for candidate in &duplicates[1..] {
                let better = (candidate.verification.is_verified(), candidate.confidence)
                    > (target.verification.is_verified(), target.confidence);
                if better {
                    target = candidate;
                }
            }
            tx.add_sources(target.uid, new.sources.clone(), actor)?;
            let mut tags: BTreeSet<String> = target.tags.iter().cloned().collect();
            tags.extend(new.tags.iter().cloned());
            let mut changes = MemoryChanges {
                confidence: Some(if is_user {
                    1.0
                } else {
                    combine(target.confidence, new.confidence)
                }),
                importance: Some(target.importance.max(new.importance)),
                tags: Some(tags.into_iter().collect()),
                ..MemoryChanges::default()
            };
            if new.verification.is_verified() && !target.verification.is_verified() {
                changes.verification = Some(new.verification);
                changes.status = Some(MemoryStatus::Active);
            } else if target.status == MemoryStatus::Disputed && user_says(new.verification) {
                changes.status = Some(MemoryStatus::Active);
                changes.verification = Some(new.verification);
            }
            let merged = tx.update_memory(
                target.uid,
                changes,
                actor,
                &format!("merged duplicate: {reason}"),
            )?;
            for (other_uid, relation) in &v.links {
                tx.link(merged.uid, *other_uid, *relation, merged.confidence, actor)?;
            }
            if merged.status == MemoryStatus::Active && new_value.is_some() {
                Self::settle_slot(tx, &merged, &same_slot, actor)?;
            }
            return Ok(MemoryWriteResult {
                outcome: WriteOutcome::Merged,
                memory: Some(merged),
                related: duplicates.iter().map(|d| d.uid).collect(),
                reason: "duplicate of an existing memory".into(),
            });
        }

        let conflicting: Vec<MemoryRecord> = same_slot
            .iter()
            .filter(|r| is_live(r.status))
            .cloned()
            .collect();
        if !conflicting.is_empty() {
            let verified_existing: Vec<&MemoryRecord> = conflicting
                .iter()
                .filter(|r| r.status == MemoryStatus::Active && r.verification.is_verified())
                .collect();
            let related_uids: Vec<Uuid> = conflicting.iter().map(|r| r.uid).collect();
            if user_says(new.verification) && !verified_existing.is_empty() {
                // The user corrected / changed a fact: same memory, new version, history keeps
                // the old value.
                let target = verified_existing[0];
                tx.add_sources(target.uid, new.sources.clone(), actor)?;
                let updated = tx.update_memory(
                    target.uid,
                    MemoryChanges {
                        content: Some(new.content.clone()),
                        content_norm: Some(new.content_norm.clone()),
                        object: new.object.clone(),
                        verification: Some(new.verification),
                        status: Some(MemoryStatus::Active),
                        confidence: Some(if is_user {
                            1.0
                        } else {
                            new.confidence.max(0.8)
                        }),
                        importance: Some(target.importance.max(new.importance)),
                        sensitivity: Some(target.sensitivity.max(new.sensitivity)),
                        ..MemoryChanges::default()
                    },
                    actor,
                    &format!("corrected by the user: {reason}"),
                )?;
                Self::settle_slot(tx, &updated, &conflicting, actor)?;
                return Ok(MemoryWriteResult {
                    outcome: WriteOutcome::Updated,
                    memory: Some(updated),
                    related: related_uids,
                    reason:
                        "the user's statement replaced the previous value (kept in the version history)"
                            .into(),
                });
            }
            if new.verification.is_verified() && verified_existing.is_empty() {
                let links = v.links.clone();
                let created = tx.insert_memory(new, actor, reason)?;
                Self::settle_slot(tx, &created, &conflicting, actor)?;
                for (other_uid, relation) in &links {
                    tx.link(
                        created.uid,
                        *other_uid,
                        *relation,
                        created.confidence,
                        actor,
                    )?;
                }
                return Ok(MemoryWriteResult {
                    outcome: WriteOutcome::Updated,
                    memory: Some(created),
                    related: related_uids,
                    reason: "verified value replaced unverified ones".into(),
                });
            }
            let mut disputed_insert = new;
            disputed_insert.status = MemoryStatus::Disputed;
            let disputed =
                tx.insert_memory(disputed_insert, actor, &format!("conflict: {reason}"))?;
            for other in &conflicting {
                tx.link(
                    disputed.uid,
                    other.uid,
                    LinkRelation::Contradicts,
                    disputed.confidence,
                    actor,
                )?;
                if other.status == MemoryStatus::Candidate {
                    tx.update_memory(
                        other.uid,
                        MemoryChanges {
                            status: Some(MemoryStatus::Disputed),
                            ..MemoryChanges::default()
                        },
                        actor,
                        "conflicting value",
                    )?;
                }
            }
            return Ok(MemoryWriteResult {
                outcome: WriteOutcome::Conflict,
                memory: Some(disputed),
                related: related_uids,
                reason:
                    "conflicts with an existing memory; stored as disputed until the user decides"
                        .into(),
            });
        }

        let created = tx.insert_memory(new, actor, reason)?;
        for (other_uid, relation) in &v.links {
            tx.link(
                created.uid,
                *other_uid,
                *relation,
                created.confidence,
                actor,
            )?;
        }
        Ok(MemoryWriteResult {
            outcome: WriteOutcome::Created,
            memory: Some(created),
            related: Vec::new(),
            reason: "stored".into(),
        })
    }

    fn settle_slot(
        tx: &dyn MemoryTx,
        winner: &MemoryRecord,
        others: &[MemoryRecord],
        actor: &str,
    ) -> LaiResult<()> {
        for other in others {
            if other.uid == winner.uid || !is_live(other.status) {
                continue;
            }
            if let (Some(a), Some(b)) = (&other.object, &winner.object) {
                if normalize_value(a) == normalize_value(b) {
                    continue;
                }
            }
            tx.update_memory(
                other.uid,
                MemoryChanges {
                    status: Some(MemoryStatus::Superseded),
                    superseded_by: Some(winner.uid),
                    ..MemoryChanges::default()
                },
                actor,
                "superseded by a verified value",
            )?;
            tx.link(winner.uid, other.uid, LinkRelation::Supersedes, 1.0, actor)?;
        }
        Ok(())
    }

    // ================================================================== writes

    /// Validate and write within an existing transaction (used by consolidation's batch commit).
    /// An associated function (no `&self`) so that it can run inside a `'static` transaction body.
    pub fn write_in_tx(
        tx: &dyn MemoryTx,
        proposal: &MemoryProposal,
        principal: &Principal,
        reason: &str,
    ) -> LaiResult<MemoryWriteResult> {
        match Self::resolve(tx, proposal, principal) {
            Ok(validated) => Self::decide(tx, validated, reason),
            Err(Reject::Rejected(reason)) => Ok(MemoryWriteResult {
                outcome: WriteOutcome::Rejected,
                memory: None,
                related: Vec::new(),
                reason,
            }),
            Err(Reject::Error(err)) => Err(err),
        }
    }

    /// Python default: `reason="remember"`.
    pub async fn remember(
        &self,
        proposal: MemoryProposal,
        principal: Principal,
        reason: &str,
    ) -> LaiResult<MemoryWriteResult> {
        let kind = proposal.kind;
        let (p, pr, r) = (proposal, principal.clone(), reason.to_string());
        let result = transact(self.store.as_ref(), move |tx| {
            Self::write_in_tx(tx, &p, &pr, &r)
        })
        .await?;
        self.after_write(&result, &principal, kind).await?;
        Ok(result)
    }

    /// Dry-run validation: `None` if the proposal would be accepted, else the rejection reason.
    /// Nothing validation wrote is kept (the transaction is rolled back).
    pub async fn check(
        &self,
        proposal: MemoryProposal,
        principal: Principal,
    ) -> LaiResult<Option<String>> {
        let outcome: Arc<Mutex<Option<Option<String>>>> = Arc::new(Mutex::new(None));
        let captured = outcome.clone();
        let result = transact(self.store.as_ref(), move |tx| -> LaiResult<()> {
            let reason = match Self::resolve(tx, &proposal, &principal) {
                Ok(_) => None,
                Err(Reject::Rejected(reason)) => Some(reason),
                Err(Reject::Error(err)) => return Err(err),
            };
            *captured.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason);
            // Roll back anything validation wrote.
            Err(LaiError::internal("memory dry run"))
        })
        .await;
        let decided = outcome.lock().unwrap_or_else(|e| e.into_inner()).take();
        match (decided, result) {
            (Some(reason), _) => Ok(reason),
            (None, Err(err)) => Err(err),
            (None, Ok(())) => Ok(None),
        }
    }

    async fn after_write(
        &self,
        result: &MemoryWriteResult,
        principal: &Principal,
        kind: MemoryKind,
    ) -> LaiResult<()> {
        if let (Some(memory), Some(_)) = (&result.memory, self.active_embedder()) {
            // An embedding failure never loses the memory.
            if let Err(err) = self.embed(std::slice::from_ref(memory)).await {
                log::error!("memory.embedding_failed: {err}");
            }
        }
        let outcome = if result.outcome == WriteOutcome::Rejected {
            AuditOutcome::Denied
        } else {
            AuditOutcome::Success
        };
        let mut details = JsonMap::new();
        details.insert("outcome".into(), result.outcome.as_str().into());
        details.insert("kind".into(), kind.as_str().into());
        details.insert(
            "uid".into(),
            result
                .memory
                .as_ref()
                .map_or(JsonValue::Null, |m| m.uid.to_string().into()),
        );
        details.insert(
            "verification".into(),
            result
                .memory
                .as_ref()
                .map_or(JsonValue::Null, |m| m.verification.as_str().into()),
        );
        details.insert("principal".into(), principal.kind.as_str().into());
        details.insert("reason".into(), truncate_chars(&result.reason, 200).into());
        let mut event =
            AuditEvent::new("memory.write", &principal.name, outcome).with_details(details);
        event.session_id = principal.session_id;
        self.audit.record(event).await
    }

    fn require_user(principal: &Principal, action: &str) -> LaiResult<()> {
        if principal.kind != PrincipalKind::User {
            return Err(LaiError::permission_denied(format!(
                "only the user can {action} memories"
            ))
            .detail("principal", principal.kind.as_str()));
        }
        Ok(())
    }

    async fn change(
        &self,
        uid: Uuid,
        principal: &Principal,
        changes: MemoryChanges,
        reason: &str,
        event: &str,
    ) -> LaiResult<MemoryWriteResult> {
        let (changed_by, why) = (principal.name.clone(), reason.to_string());
        let result = transact(self.store.as_ref(), move |tx| {
            let Some(current) = tx.memory(uid)? else {
                return Err(LaiError::not_found("memory not found").detail("uid", uid.to_string()));
            };
            let mut changes = changes;
            if changes.content.is_some() || changes.object.is_some() {
                changes.sensitivity = Some(sensitivity_after(&current, &changes));
            }
            let memory = tx.update_memory(uid, changes, &changed_by, &why)?;
            Ok(MemoryWriteResult {
                outcome: WriteOutcome::Updated,
                memory: Some(memory),
                related: Vec::new(),
                reason: why,
            })
        })
        .await?;
        let mut details = JsonMap::new();
        details.insert("uid".into(), uid.to_string().into());
        details.insert("reason".into(), truncate_chars(reason, 200).into());
        self.audit
            .record(
                AuditEvent::new(event, &principal.name, AuditOutcome::Success)
                    .with_details(details),
            )
            .await?;
        if let (Some(memory), Some(_)) = (&result.memory, self.active_embedder()) {
            // The change is already committed: an embedding failure is logged and never reported
            // as a failed edit (same policy as `after_write`, L-4).
            if let Err(err) = self.embed(std::slice::from_ref(memory)).await {
                log::error!("memory.embedding_failed: {err}");
            }
        }
        Ok(result)
    }

    /// Python defaults: every field `None`, `reason="corrected by the user"`.
    #[allow(clippy::too_many_arguments)]
    pub async fn correct(
        &self,
        uid: Uuid,
        principal: &Principal,
        content: Option<&str>,
        object: Option<&str>,
        importance: Option<f64>,
        tags: Option<Vec<String>>,
        reason: &str,
    ) -> LaiResult<MemoryWriteResult> {
        Self::require_user(principal, "edit")?;
        let text = [content.unwrap_or(""), object.unwrap_or("")]
            .into_iter()
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if let Some(secret) = find_secret(&text) {
            return Ok(MemoryWriteResult {
                outcome: WriteOutcome::Rejected,
                memory: None,
                related: Vec::new(),
                reason: format!("contains a secret ({secret})"),
            });
        }
        let mut changes = MemoryChanges {
            verification: Some(Verification::UserConfirmed),
            status: Some(MemoryStatus::Active),
            confidence: Some(1.0),
            ..MemoryChanges::default()
        };
        if let Some(content) = content {
            changes.content = Some(content.trim().to_string());
            changes.content_norm = Some(normalize(content));
        }
        if let Some(object) = object {
            changes.object = Some(object.trim().to_string());
        }
        if let Some(importance) = importance {
            changes.importance = Some(importance);
        }
        if let Some(tags) = &tags {
            changes.tags = Some(casefold_tags(tags));
        }
        changes.validate()?;
        self.change(uid, principal, changes, reason, "memory.correct")
            .await
    }

    /// The user confirms a candidate / disputed memory: it becomes active and verified.
    pub async fn verify(&self, uid: Uuid, principal: &Principal) -> LaiResult<MemoryWriteResult> {
        Self::require_user(principal, "verify")?;
        let record = self.store.get(uid).await?.ok_or_else(|| {
            LaiError::not_found("memory not found").detail("uid", uid.to_string())
        })?;
        let result = self
            .change(
                uid,
                principal,
                MemoryChanges {
                    verification: Some(Verification::UserConfirmed),
                    status: Some(MemoryStatus::Active),
                    confidence: Some(1.0),
                    ..MemoryChanges::default()
                },
                "confirmed by the user",
                "memory.verify",
            )
            .await?;
        if record.predicate.is_some() {
            if let Some(winner) = result.memory.clone() {
                let actor = principal.name.clone();
                transact(self.store.as_ref(), move |tx| {
                    let others = tx.related_candidates(
                        &winner.subject,
                        winner.predicate.as_deref(),
                        &normalize(&winner.content),
                        winner.kind,
                    )?;
                    Self::settle_slot(tx, &winner, &others, &actor)
                })
                .await?;
            }
        }
        Ok(result)
    }

    pub async fn retract(
        &self,
        uid: Uuid,
        principal: &Principal,
        reason: &str,
    ) -> LaiResult<MemoryWriteResult> {
        let record = self.store.get(uid).await?.ok_or_else(|| {
            LaiError::not_found("memory not found").detail("uid", uid.to_string())
        })?;
        match principal.kind {
            PrincipalKind::Agent => {
                let own_working = record.kind == MemoryKind::Working
                    && ((principal.task_id.is_some() && record.task_id == principal.task_id)
                        || (principal.session_id.is_some()
                            && record.session_id == principal.session_id));
                if !own_working {
                    return Err(LaiError::permission_denied(
                        "the agent can only retract its own working memory",
                    ));
                }
            }
            PrincipalKind::User => {}
            PrincipalKind::System => {
                return Err(LaiError::permission_denied(
                    "only the user can retract memories",
                ))
            }
        }
        self.change(
            uid,
            principal,
            MemoryChanges {
                status: Some(MemoryStatus::Retracted),
                ..MemoryChanges::default()
            },
            reason,
            "memory.retract",
        )
        .await
    }

    /// Delete with propagation (see the store). Only the user, or the system applying the user's
    /// retention setting, may erase.
    pub async fn erase(
        &self,
        target: ErasureTarget,
        target_id: Option<String>,
        principal: &Principal,
        reason: Option<String>,
        cutoff: Option<Timestamp>,
    ) -> LaiResult<ErasureReport> {
        let allowed = principal.kind == PrincipalKind::User
            || (principal.kind == PrincipalKind::System && target == ErasureTarget::Retention);
        if !allowed {
            return Err(LaiError::permission_denied(
                "only the user can delete memories",
            ));
        }
        *self.last_query.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let report = self
            .store
            .erase(target, target_id.clone(), &principal.name, reason, cutoff)
            .await?;
        if let Some(on_erase) = &self.on_erase {
            // The daily retention run usually finds nothing to delete.
            if target != ErasureTarget::Retention || report.removed.values().any(|n| *n > 0) {
                on_erase();
            }
        }
        let mut removed = JsonMap::new();
        for (k, v) in &report.removed {
            removed.insert(k.clone(), (*v).into());
        }
        let mut details = JsonMap::new();
        details.insert("target".into(), target.as_str().into());
        details.insert(
            "target_id".into(),
            target_id.map_or(JsonValue::Null, JsonValue::from),
        );
        details.insert("removed".into(), JsonValue::Object(removed));
        self.audit
            .record(
                AuditEvent::new("memory.erase", &principal.name, AuditOutcome::Success)
                    .with_details(details),
            )
            .await?;
        Ok(report)
    }

    // ================================================================== reads

    fn scope(&self, query: MemoryQuery, principal: &Principal) -> MemoryQuery {
        if principal.kind == PrincipalKind::User {
            return query;
        }
        let mut statuses: Vec<MemoryStatus> = query
            .statuses
            .iter()
            .copied()
            .filter(|s| is_live(*s))
            .collect();
        if statuses.is_empty() {
            statuses = vec![MemoryStatus::Active];
        }
        MemoryQuery {
            statuses,
            include_sensitive: query.include_sensitive && (self.agent_reads_sensitive)(),
            session_id: principal.session_id,
            task_id: principal.task_id,
            ..query
        }
    }

    pub async fn get(&self, uid: Uuid, principal: &Principal) -> LaiResult<MemoryDetail> {
        let detail = self.store.detail(uid).await?.ok_or_else(|| {
            LaiError::not_found("memory not found").detail("uid", uid.to_string())
        })?;
        if principal.kind != PrincipalKind::User
            && detail.memory.sensitivity == Sensitivity::Sensitive
            && !(self.agent_reads_sensitive)()
        {
            return Err(LaiError::permission_denied("this memory is sensitive"));
        }
        Ok(detail)
    }

    /// Python default: `offset=0`.
    pub async fn list_memories(
        &self,
        query: MemoryQuery,
        principal: &Principal,
        offset: i64,
    ) -> LaiResult<Vec<MemoryRecord>> {
        self.store
            .list_memories(self.scope(query, principal), offset)
            .await
    }

    pub async fn search(
        &self,
        query: MemoryQuery,
        principal: &Principal,
    ) -> LaiResult<Vec<MemoryHit>> {
        let q = self.scope(query, principal);
        if q.text.trim().is_empty() {
            let records = self.store.list_memories(q, 0).await?;
            return Ok(records
                .into_iter()
                .map(|r| MemoryHit {
                    score: r.importance,
                    snippet: truncate_chars(&r.content, 300),
                    method: RetrievalMethod::Fts,
                    memory: r,
                })
                .collect());
        }
        let pool = q.limit * 4;
        let fts = self.store.search_fts(q.clone(), pool).await?;
        let mut fts_rank: HashMap<Uuid, usize> = HashMap::new();
        let mut order: Vec<Uuid> = Vec::new();
        for (rank, hit) in fts.iter().enumerate() {
            if !fts_rank.contains_key(&hit.uid) {
                order.push(hit.uid);
            }
            // dict comprehension: a repeated key keeps its last rank.
            fts_rank.insert(hit.uid, rank);
        }
        let now = utc_now();
        // The same filters the FTS query applies in SQL. Vector candidates come from every stored
        // vector, so each one is checked here.
        let allowed = |r: &MemoryRecord| {
            q.statuses.contains(&r.status)
                && (q.include_sensitive || r.sensitivity != Sensitivity::Sensitive)
                && q.kinds
                    .as_ref()
                    .map_or(true, |kinds| kinds.is_empty() || kinds.contains(&r.kind))
                && r.confidence >= q.min_confidence
                && q.tags.as_ref().map_or(true, |tags| {
                    tags.is_empty() || r.tags.iter().any(|t| tags.contains(t))
                })
                && r.valid_until.map_or(true, |until| until > now)
                // Working memory is only visible inside its own session / task.
                && (r.kind != MemoryKind::Working
                    || (r.session_id.is_some() && r.session_id == q.session_id)
                    || (r.task_id.is_some() && r.task_id == q.task_id))
        };
        let mut by_uid: HashMap<Uuid, MemoryRecord> = HashMap::new();
        let mut vector_rank: HashMap<Uuid, usize> = HashMap::new();
        let mut vector_order: Vec<Uuid> = Vec::new();
        if self.active_embedder().is_some() {
            // Walk the ranking in pool-sized chunks and keep the first `pool` candidates the query may
            // see, so filtered-out vectors never crowd out allowed ones.
            let want = pool.max(0) as usize;
            let ranked = self
                .vector_ranks(
                    &q.text,
                    &q.statuses,
                    want.max(1).saturating_mul(VECTOR_CHUNKS_MAX),
                )
                .await;
            match ranked {
                Ok(ranked) => {
                    for chunk in ranked.chunks(want.max(1)).take(VECTOR_CHUNKS_MAX) {
                        if vector_order.len() >= want {
                            break;
                        }
                        for record in self.store.records(chunk.to_vec()).await? {
                            by_uid.insert(record.uid, record);
                        }
                        for uid in chunk {
                            if vector_order.len() >= want {
                                break;
                            }
                            if by_uid.get(uid).is_some_and(|r| allowed(r)) {
                                vector_rank.insert(*uid, vector_order.len());
                                vector_order.push(*uid);
                            }
                        }
                    }
                }
                Err(err) => log::error!("memory.vector_search_failed: {err}"),
            }
        }
        let mut seen: HashSet<Uuid> = HashSet::new();
        let uids: Vec<Uuid> = order
            .into_iter()
            .chain(vector_order)
            .filter(|uid| seen.insert(*uid))
            .collect();
        let missing: Vec<Uuid> = uids
            .iter()
            .filter(|uid| !by_uid.contains_key(uid))
            .copied()
            .collect();
        if !missing.is_empty() {
            for record in self.store.records(missing).await? {
                by_uid.insert(record.uid, record);
            }
        }
        let best = fts
            .iter()
            .map(|h| -h.bm25)
            .fold(None, |acc: Option<f64>, x| {
                Some(acc.map_or(x, |a| a.max(x)))
            })
            .unwrap_or(1.0);
        let best = if best == 0.0 { 1.0 } else { best };
        let mut scored: Vec<MemoryHit> = Vec::new();
        for uid in &uids {
            let Some(record) = by_uid.get(uid) else {
                continue;
            };
            if !allowed(record) {
                continue;
            }
            let (relevance, method) = if !vector_rank.is_empty() {
                let relevance = [&fts_rank, &vector_rank]
                    .iter()
                    .filter_map(|ranks| ranks.get(uid))
                    .map(|rank| 1.0 / (RRF_K + *rank as f64))
                    .sum::<f64>()
                    * RRF_K
                    / 2.0;
                let method = match (fts_rank.contains_key(uid), vector_rank.contains_key(uid)) {
                    (true, true) => RetrievalMethod::Hybrid,
                    (true, false) => RetrievalMethod::Fts,
                    _ => RetrievalMethod::Vector,
                };
                (relevance, method)
            } else {
                let bm25 = fts.iter().find(|h| h.uid == *uid).map_or(0.0, |h| h.bm25);
                ((-bm25).max(0.0) / best, RetrievalMethod::Fts)
            };
            let age_days = (now.seconds_since(&record.updated_at) / 86_400.0).max(0.0);
            let mut score = 0.6 * relevance
                + 0.15 * record.importance
                + 0.15 * record.confidence
                + 0.1 * (-age_days / 90.0).exp();
            if !record.verification.is_verified() || record.status != MemoryStatus::Active {
                score *= 0.7;
            }
            scored.push(MemoryHit {
                memory: record.clone(),
                score: round_to(score, 6),
                snippet: truncate_chars(&record.content, 300),
                method,
            });
        }
        scored.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        if let Some(reranker) = &self.reranker {
            scored = reranker.rerank(&q.text, scored).await?;
        }
        scored.truncate(q.limit.max(0) as usize);
        self.store
            .touch(scored.iter().map(|h| h.memory.uid).collect())
            .await?;
        Ok(scored)
    }

    /// Verified, non-sensitive memories relevant to `text` plus the user's standing preferences
    /// (procedural memories), for automatic inclusion in a prompt.
    pub async fn recall_for_context(
        &self,
        text: &str,
        session_id: Option<Uuid>,
        limit: i64,
    ) -> LaiResult<Vec<MemoryHit>> {
        if limit <= 0 {
            // Recall is switched off (memory.retrieval_max_items = 0): nothing at all goes into the
            // prompt, standing preferences included.
            return Ok(Vec::new());
        }
        let principal = Principal {
            kind: PrincipalKind::System,
            name: "context".into(),
            session_id,
            task_id: None,
        };
        let relevant = self
            .search(
                MemoryQuery {
                    text: text.to_string(),
                    statuses: vec![MemoryStatus::Active],
                    session_id,
                    limit,
                    ..MemoryQuery::default()
                },
                &principal,
            )
            .await?;
        let standing = self
            .store
            .list_memories(
                MemoryQuery {
                    kinds: Some(vec![MemoryKind::Procedural]),
                    statuses: vec![MemoryStatus::Active],
                    limit: 5,
                    ..MemoryQuery::default()
                },
                0,
            )
            .await?;
        let seen: HashSet<Uuid> = relevant.iter().map(|h| h.memory.uid).collect();
        let extra = standing
            .into_iter()
            .filter(|r| !seen.contains(&r.uid))
            .map(|r| MemoryHit {
                score: r.importance,
                snippet: truncate_chars(&r.content, 300),
                method: RetrievalMethod::Fts,
                memory: r,
            });
        // Standing preferences first, but never more than `limit` memories in all.
        Ok(extra
            .chain(relevant)
            .filter(|h| h.memory.verification.is_verified())
            .take(limit as usize)
            .collect())
    }

    pub async fn stats(&self) -> LaiResult<indexmap::IndexMap<String, i64>> {
        self.store.stats().await
    }

    pub async fn expire_working(&self) -> LaiResult<i64> {
        self.store.expire_working().await
    }

    // ================================================================== embeddings

    /// The embedder when it is configured and currently usable.
    fn active_embedder(&self) -> Option<&Arc<dyn EmbeddingProvider>> {
        self.embedder.as_ref().filter(|e| e.active())
    }

    pub fn embedder(&self) -> Option<&Arc<dyn EmbeddingProvider>> {
        self.embedder.as_ref()
    }

    async fn embed(&self, records: &[MemoryRecord]) -> LaiResult<()> {
        let Some(embedder) = self.active_embedder() else {
            return Ok(());
        };
        if records.is_empty() {
            return Ok(());
        }
        let vectors = embedder
            .embed(records.iter().map(|r| r.content.clone()).collect())
            .await?;
        if vectors.len() != records.len() {
            return Err(LaiError::internal(
                "the embedder returned the wrong number of vectors",
            ));
        }
        let dimensions = embedder.dimensions();
        for (record, vector) in records.iter().zip(vectors) {
            if vector.len() != dimensions {
                return Err(LaiError::internal("embedding has the wrong dimension"));
            }
            let packed = pack_normalized(&vector);
            self.store
                .put_embedding(
                    record.uid,
                    &embedder.model_name(),
                    packed,
                    dimensions as i64,
                    &content_sha256(&record.content),
                )
                .await?;
        }
        Ok(())
    }

    /// The memories nearest to `text` by the active model, best first (at most `limit`).
    async fn vector_ranks(
        &self,
        text: &str,
        statuses: &[MemoryStatus],
        limit: usize,
    ) -> LaiResult<Vec<Uuid>> {
        let Some(embedder) = self.active_embedder() else {
            return Ok(Vec::new());
        };
        let model = embedder.model_name();
        // Embedding the question may start a worker and load a model of hundreds of MB.
        if !self.store.has_embeddings(&model, statuses.to_vec()).await? {
            return Ok(Vec::new());
        }
        // One turn asks for the same text again when its prompt is built again.
        let key = (model.clone(), content_sha256(text));
        let kept = {
            let last = self.last_query.lock().unwrap_or_else(|e| e.into_inner());
            last.as_ref()
                .filter(|(k, _)| *k == key)
                .map(|(_, vector)| vector.clone())
        };
        let query = match kept {
            Some(vector) => vector,
            None => {
                let raw = embedder.embed_query(text.to_string()).await?;
                let norm = norm_or_one(&raw);
                let vector: Vec<f64> = raw.iter().map(|x| x / norm).collect();
                *self.last_query.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some((key, vector.clone()));
                vector
            }
        };
        self.store.nearest(&model, query, limit).await
    }
}

fn norm_or_one(vector: &[f64]) -> f64 {
    let norm = vector.iter().map(|x| x * x).sum::<f64>().sqrt();
    if norm == 0.0 {
        1.0
    } else {
        norm
    }
}

/// Python `array("f", [x / norm ...]).tobytes()`: native-endian f32; little-endian on every
/// platform the core runs on.
pub fn pack_normalized(vector: &[f64]) -> Vec<u8> {
    let norm = norm_or_one(vector);
    vector
        .iter()
        .flat_map(|x| ((x / norm) as f32).to_le_bytes())
        .collect()
}

pub fn unpack_f32(blob: &[u8]) -> LaiResult<Vec<f64>> {
    if blob.len() % 4 != 0 {
        return Err(LaiError::internal(
            "bytes length not a multiple of item size",
        ));
    }
    Ok(blob
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f64)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packing_round_trips_a_unit_vector() {
        let packed = pack_normalized(&[3.0, 4.0]);
        assert_eq!(packed.len(), 8);
        let back = unpack_f32(&packed).unwrap();
        assert!((back[0] - 0.6).abs() < 1e-6 && (back[1] - 0.8).abs() < 1e-6);
        assert!(unpack_f32(&[0, 1, 2]).is_err());
    }

    #[test]
    fn evidence_combines_below_certainty() {
        assert!((combine(0.5, 0.5) - 0.75).abs() < 1e-12);
        assert_eq!(combine(0.99, 0.99), 0.99);
    }
}
