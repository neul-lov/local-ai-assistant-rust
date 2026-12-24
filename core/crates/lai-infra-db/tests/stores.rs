//! Store-level parts of the Python integration tests (`test_long_term_memory.py`,
//! `test_context_lifecycle.py`, `test_phase4_notifications.py`, `test_unsaved_chat.py`,
//! `test_phase3_core.py`) plus direct coverage of every store's contract.
//!
//! The parts of those tests that need application services (MemoryManager, ContextManager,
//! ConsolidationService, CoreApplication over IPC) belong to the crates that port those services.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use chrono::Duration;
use lai_contracts::chat::{ChatRole, ChatStore};
use lai_contracts::components::agent_core::{
    AgentPhase, AgentStore, AgentTaskStatus, StatusChange, StepStatus,
};
use lai_contracts::components::context::{
    ConsolidationStage, ConsolidationTrigger, ContextStore, RunUpdate,
};
use lai_contracts::components::memory::NewArchiveEvent;
use lai_contracts::components::memory::{
    transact, ArchiveKind, ConsolidationSummaries, ErasureTarget, MemoryInsert, MemoryKind,
    MemoryQuery, MemoryStatus, MemoryStore, ResolvedSource, Sensitivity, SourceKind, Trust,
    Verification,
};
use lai_contracts::components::model_runtime::ModelFormat;
use lai_contracts::components::native_ui::{
    NewUINotification, NotificationLevel, NotificationOutbox, UINotificationKind,
};
use lai_contracts::components::permissions::{
    Capability, GrantScope, PermissionGrant, PermissionGrantStore,
};
use lai_contracts::config::DatabaseConfig;
use lai_contracts::{ErrorKind, JsonMap, LaiResult, Timestamp};
use lai_infra_db::sql::{db_error, is_constraint};
use lai_infra_db::{
    SqliteAgentStore, SqliteChatStore, SqliteContextStore, SqliteDatabase, SqliteMemoryStore,
    SqliteModelRegistry, SqliteNotificationOutbox, SqlitePermissionGrantStore,
};
use rusqlite::Connection;
use serde_json::json;
use uuid::Uuid;

struct Fixture {
    _dir: tempfile::TempDir,
    db: Arc<SqliteDatabase>,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path());
        db.start().await.unwrap();
        Self { _dir: dir, db }
    }

    async fn restart(&mut self) {
        self.db.stop().await.unwrap();
        self.db = open(self._dir.path());
        self.db.start().await.unwrap();
    }

    async fn scalar(&self, sql: &'static str) -> i64 {
        self.db
            .run(move |c| c.query_row(sql, [], |r| r.get(0)).map_err(db_error))
            .await
            .unwrap()
    }

    /// Run a statement and return the raw SQLite result (Python: `pytest.raises(sqlite3.X)`).
    async fn exec(&self, sql: String) -> rusqlite::Result<usize> {
        self.db
            .run_raw(move |c: &Connection| c.execute(&sql, []))
            .await
            .unwrap()
    }
}

fn open(root: &Path) -> Arc<SqliteDatabase> {
    Arc::new(SqliteDatabase::new(
        root.join("data").join("lai.sqlite3"),
        root.join("backups"),
        root.join("quarantine"),
        DatabaseConfig {
            backup_on_shutdown: false,
            ..DatabaseConfig::default()
        },
    ))
}

// --------------------------------------------------------------------------- memory

fn message(session: Uuid, text: &str, trust: Trust) -> NewArchiveEvent {
    let mut e = NewArchiveEvent::new(
        format!("test:{}", Uuid::new_v4()),
        ArchiveKind::Message,
        trust,
        text,
    );
    e.session_id = Some(session);
    e.role = Some("user".into());
    e
}

fn insert(
    content: &str,
    predicate: Option<&str>,
    object: Option<&str>,
    source: ResolvedSource,
) -> MemoryInsert {
    MemoryInsert {
        uid: Uuid::new_v4(),
        kind: MemoryKind::Semantic,
        subject: "user".into(),
        predicate: predicate.map(str::to_string),
        object: object.map(str::to_string),
        content: content.into(),
        content_norm: content.to_lowercase(),
        status: MemoryStatus::Active,
        verification: Verification::UserStated,
        sensitivity: Sensitivity::Normal,
        confidence: 0.9,
        importance: 0.5,
        session_id: None,
        task_id: None,
        valid_until: None,
        tags: Vec::new(),
        sources: vec![source],
    }
}

fn event_source(event_id: i64, excerpt: &str) -> ResolvedSource {
    ResolvedSource {
        kind: SourceKind::ArchiveEvent,
        archive_event_id: Some(event_id),
        memory_uid: None,
        excerpt: excerpt.into(),
        trust: Trust::User,
    }
}

/// A user-entered fact: its text is archived as its own source (as the Memory Manager does).
async fn remember(store: &SqliteMemoryStore, session: Uuid, content: &str) -> Uuid {
    let (event,) = {
        let events = store
            .archive(vec![message(session, content, Trust::User)])
            .await
            .unwrap();
        (events[0].clone(),)
    };
    let new = insert(content, None, None, event_source(event.id, content));
    let uid = new.uid;
    transact(store, move |tx| {
        tx.insert_memory(new, "user:ui", "test").map(|_| ())
    })
    .await
    .unwrap();
    uid
}

async fn top(store: &SqliteMemoryStore, text: &str) -> Option<Uuid> {
    let q = MemoryQuery {
        text: text.into(),
        limit: 3,
        ..MemoryQuery::default()
    };
    store.search_fts(q, 3).await.unwrap().first().map(|h| h.uid)
}

#[tokio::test]
async fn korean_fts_finds_words_with_particles() {
    let f = Fixture::new().await;
    let store = SqliteMemoryStore::new(f.db.clone());
    let session = Uuid::new_v4();
    let coffee = remember(&store, session, "사용자는 아메리카노 커피를 가장 좋아한다").await;
    let cat = remember(&store, session, "사용자는 고양이 두 마리를 키운다").await;
    let trip = remember(
        &store,
        session,
        "사용자는 내년 봄에 제주도 여행을 계획하고 있다",
    )
    .await;
    let english = remember(&store, session, "The user prefers dark mode in every app").await;

    assert_eq!(top(&store, "커피 뭐 좋아해?").await, Some(coffee));
    assert_eq!(top(&store, "아메리카노가").await, Some(coffee));
    assert_eq!(top(&store, "고양이를 몇 마리 키워?").await, Some(cat));
    assert_eq!(top(&store, "제주도 여행은 언제?").await, Some(trip));
    assert_eq!(top(&store, "dark MODE").await, Some(english));
    assert_eq!(top(&store, "우주선").await, None);
    // FTS5 syntax in user input is inert.
    assert_eq!(top(&store, "\"NEAR( OR AND * ^").await, None);

    // The archive is searchable the same way.
    let hits = store
        .search_archive("커피", Some(session), None, 10)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    f.db.stop().await.unwrap();
}

#[tokio::test]
async fn archive_is_idempotent_by_uid() {
    let f = Fixture::new().await;
    let store = SqliteMemoryStore::new(f.db.clone());
    let session = Uuid::new_v4();
    let e = message(session, "한 번만 저장", Trust::User);
    let first = store.archive(vec![e.clone()]).await.unwrap();
    let again = store.archive(vec![e.clone()]).await.unwrap();
    assert_eq!(first[0].id, again[0].id);
    assert_eq!(
        store.event_by_uid(&e.event_uid).await.unwrap().unwrap().id,
        first[0].id
    );
    let mut changed = e.clone();
    changed.content = "다른 내용".into();
    let err = store.archive(vec![changed]).await.unwrap_err();
    assert!(err.message.contains("different content"), "{}", err.message);
    f.db.stop().await.unwrap();
}

#[tokio::test]
async fn archive_and_versions_are_immutable() {
    let f = Fixture::new().await;
    let store = SqliteMemoryStore::new(f.db.clone());
    let session = Uuid::new_v4();
    let events = store
        .archive(vec![message(session, "변경 불가 기록", Trust::User)])
        .await
        .unwrap();
    let new = insert(
        "변경 불가 사실",
        None,
        None,
        event_source(events[0].id, "변경 불가"),
    );
    transact(&store, move |tx| {
        tx.insert_memory(new, "system:consolidation", "test")
            .map(|_| ())
    })
    .await
    .unwrap();

    for sql in [
        "UPDATE archive_events SET content = 'x'",
        "DELETE FROM archive_events",
        "UPDATE memory_versions SET content = 'x'",
        "DELETE FROM memory_versions",
        "DELETE FROM memories",
    ] {
        let err = f.exec(sql.to_string()).await.unwrap_err();
        assert!(is_constraint(&err), "{sql}: {err}");
    }
    f.db.stop().await.unwrap();
}

#[tokio::test]
async fn updates_add_versions() {
    let f = Fixture::new().await;
    let store = SqliteMemoryStore::new(f.db.clone());
    let uid = remember(&store, Uuid::new_v4(), "사용자는 녹차를 좋아한다").await;
    let record = transact(&store, move |tx| {
        tx.update_memory(
            uid,
            lai_contracts::components::memory::MemoryChanges {
                content: Some("사용자는 홍차를 좋아한다".into()),
                content_norm: Some("사용자는 홍차를 좋아한다".into()),
                ..Default::default()
            },
            "user:ui",
            "correction",
        )
    })
    .await
    .unwrap();
    assert_eq!(record.version, 2);
    let detail = store.detail(uid).await.unwrap().unwrap();
    assert_eq!(detail.versions.len(), 2);
    assert_eq!(top(&store, "홍차").await, Some(uid));
    assert_eq!(top(&store, "녹차").await, None);
    f.db.stop().await.unwrap();
}

#[tokio::test]
async fn erasing_a_message_propagates_to_derived_memories() {
    let f = Fixture::new().await;
    let store = SqliteMemoryStore::new(f.db.clone());
    let session = Uuid::new_v4();
    let events = store
        .archive(vec![message(
            session,
            "내 강아지 이름은 콩이야",
            Trust::User,
        )])
        .await
        .unwrap();
    let event_id = events[0].id;
    let base = insert(
        "사용자의 강아지 이름은 콩이다",
        Some("dog_name"),
        Some("콩"),
        event_source(event_id, "강아지 이름은 콩이야"),
    );
    let base_uid = base.uid;
    let derived = insert(
        "사용자는 강아지를 키운다",
        Some("has_dog"),
        None,
        ResolvedSource {
            kind: SourceKind::Memory,
            archive_event_id: None,
            memory_uid: Some(base_uid),
            excerpt: String::new(),
            trust: Trust::System,
        },
    );
    transact(&store, move |tx| {
        tx.insert_memory(base, "system:consolidation", "test")?;
        tx.insert_memory(derived, "system:consolidation", "test")?;
        Ok(())
    })
    .await
    .unwrap();
    let unrelated = remember(&store, session, "사용자는 수영을 배운다").await;

    let report = store
        .erase(
            ErasureTarget::Event,
            Some(event_id.to_string()),
            "user:ui",
            Some("user request".into()),
            None,
        )
        .await
        .unwrap();
    assert_eq!(report.removed["archive_events"], 1);
    assert_eq!(report.removed["memories"], 2);
    let all_statuses = MemoryQuery {
        text: "강아지 콩".into(),
        statuses: vec![
            MemoryStatus::Candidate,
            MemoryStatus::Active,
            MemoryStatus::Disputed,
            MemoryStatus::Superseded,
            MemoryStatus::Retracted,
        ],
        ..MemoryQuery::default()
    };
    assert!(store.search_fts(all_statuses, 10).await.unwrap().is_empty());
    assert!(store.get(unrelated).await.unwrap().is_some());
    assert_eq!(
        f.scalar(
            "SELECT count(*) FROM memory_versions WHERE memory_id NOT IN (SELECT id FROM memories)"
        )
        .await,
        0
    );
    assert_eq!(
        f.scalar(
            "SELECT count(*) FROM memory_sources WHERE memory_id NOT IN (SELECT id FROM memories)"
        )
        .await,
        0
    );
    assert_eq!(
        f.scalar(
            "SELECT count(*) FROM archive_events_fts WHERE archive_events_fts MATCH '\"강아\"'"
        )
        .await,
        0
    );
    let state: String =
        f.db.run(|c| {
            c.query_row("SELECT state FROM erasure_requests", [], |r| r.get(0))
                .map_err(db_error)
        })
        .await
        .unwrap();
    assert_eq!(state, "done");
    f.db.stop().await.unwrap();
}

#[tokio::test]
async fn rebuilding_the_fts_index_restores_search() {
    let f = Fixture::new().await;
    let store = SqliteMemoryStore::new(f.db.clone());
    let uid = remember(&store, Uuid::new_v4(), "사용자는 기타 연주를 배운다").await;
    f.exec("DELETE FROM memories_fts".into()).await.unwrap();
    assert_eq!(top(&store, "기타 연주").await, None);
    assert_eq!(store.rebuild_indexes().await.unwrap(), (1, 1));
    assert_eq!(top(&store, "기타 연주").await, Some(uid));
    f.db.stop().await.unwrap();
}

#[tokio::test]
async fn embeddings_round_trip() {
    let f = Fixture::new().await;
    let store = SqliteMemoryStore::new(f.db.clone());
    let uid = remember(&store, Uuid::new_v4(), "사용자는 매주 토요일에 축구를 한다").await;
    store
        .put_embedding(uid, "hash-bigram-256", vec![0u8; 256 * 4], 256, "abc")
        .await
        .unwrap();
    let stored = store.embeddings("hash-bigram-256").await.unwrap();
    assert_eq!(stored, vec![(uid, vec![0u8; 256 * 4])]);
    assert_eq!(
        f.scalar("SELECT min(dim) FROM memory_embeddings").await,
        256
    );
    f.db.stop().await.unwrap();
}

/// Vectors of `dim` numbers that depend only on `seed`.
fn vector(seed: u64, dim: usize) -> Vec<f64> {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let raw: Vec<f64> = (0..dim)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % 2001) as f64 / 1000.0 - 1.0
        })
        .collect();
    let norm = raw.iter().map(|v| v * v).sum::<f64>().sqrt();
    raw.iter().map(|v| v / norm).collect()
}

fn packed(vector: &[f64]) -> Vec<u8> {
    vector
        .iter()
        .flat_map(|v| (*v as f32).to_le_bytes())
        .collect()
}

/// How the ranking was made before `nearest`: every vector copied out and unpacked.
async fn ranked_outside(store: &SqliteMemoryStore, model: &str, query: &[f64]) -> Vec<Uuid> {
    let mut scored: Vec<(f64, Uuid)> = Vec::new();
    for (uid, blob) in store.embeddings(model).await.unwrap() {
        let stored: Vec<f64> = blob
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f64)
            .collect();
        if stored.len() == query.len() {
            let dot = query.iter().zip(&stored).map(|(a, b)| a * b).sum();
            scored.push((dot, uid));
        }
    }
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap().then(b.1.cmp(&a.1)));
    scored.into_iter().map(|(_, uid)| uid).collect()
}

#[tokio::test]
async fn nearest_ranks_as_comparing_every_vector_does() {
    let f = Fixture::new().await;
    let store = SqliteMemoryStore::new(f.db.clone());
    let live = vec![MemoryStatus::Active];
    assert!(!store.has_embeddings("m", live.clone()).await.unwrap());
    let session = Uuid::new_v4();
    for i in 0..60 {
        let uid = remember(&store, session, &format!("사용자는 {i}번 노선을 탄다")).await;
        // Not a multiple of eight, and one of another size (an earlier model with the same name).
        let dim = if i == 7 { 16 } else { 27 };
        store
            .put_embedding(uid, "m", packed(&vector(i, dim)), dim as i64, "x")
            .await
            .unwrap();
    }
    assert!(store.has_embeddings("m", live.clone()).await.unwrap());
    assert!(!store.has_embeddings("other", live).await.unwrap());
    assert!(!store
        .has_embeddings("m", vec![MemoryStatus::Disputed])
        .await
        .unwrap());
    for seed in 100..110 {
        let query = vector(seed, 27);
        let all = ranked_outside(&store, "m", &query).await;
        assert_eq!(all.len(), 59);
        for limit in [0, 1, 10, 59, 500] {
            let got = store.nearest("m", query.clone(), limit).await.unwrap();
            assert_eq!(got, all[..limit.min(59)], "seed {seed}, limit {limit}");
        }
    }
    f.db.stop().await.unwrap();
}

/// `cargo test --release -p lai-infra-db --test stores -- --ignored --nocapture nearest_speed`
#[tokio::test]
#[ignore = "a measurement, not a check"]
async fn nearest_speed() {
    let f = Fixture::new().await;
    let store = SqliteMemoryStore::new(f.db.clone());
    let session = Uuid::new_v4();
    for i in 0..3000 {
        let uid = remember(&store, session, &format!("기억 {i}")).await;
        store
            .put_embedding(uid, "m", packed(&vector(i, 1024)), 1024, "x")
            .await
            .unwrap();
    }
    let query = vector(1, 1024);
    let rounds = 20;
    let started = std::time::Instant::now();
    for _ in 0..rounds {
        ranked_outside(&store, "m", &query).await;
    }
    let before = started.elapsed() / rounds;
    let started = std::time::Instant::now();
    for _ in 0..rounds {
        store.nearest("m", query.clone(), 256).await.unwrap();
    }
    let after = started.elapsed() / rounds;
    println!("3000 vectors of 1024: copied out {before:?}, scored in place {after:?}");
    f.db.stop().await.unwrap();
}

#[tokio::test]
async fn the_newest_conversations_come_first_with_their_counts() {
    let f = Fixture::new().await;
    let chats = SqliteChatStore::new(f.db.clone());
    assert!(chats.latest_session().await.unwrap().is_none());
    let mut ids = Vec::new();
    for i in 0..5 {
        let id = chats.create_session(Some(format!("{i}"))).await.unwrap().id;
        for _ in 0..i {
            chats
                .append(id, ChatRole::User, "안녕".into(), 1)
                .await
                .unwrap();
        }
        ids.push(id);
    }
    chats
        .append(ids[1], ChatRole::User, "다시".into(), 1)
        .await
        .unwrap();
    let listed = chats.sessions(3).await.unwrap();
    let seen: Vec<(Uuid, i64)> = listed.iter().map(|s| (s.id, s.message_count)).collect();
    assert_eq!(seen, [(ids[1], 2), (ids[4], 4), (ids[3], 3)]);
    assert_eq!(chats.latest_session().await.unwrap().unwrap().id, ids[1]);
    f.db.stop().await.unwrap();
}

// --------------------------------------------------------------------------- context

async fn chat(f: &Fixture, n: usize) -> (SqliteChatStore, Uuid, Vec<i64>) {
    let chats = SqliteChatStore::new(f.db.clone());
    let session = chats.create_session(Some("pytest".into())).await.unwrap();
    let mut ids = Vec::new();
    for i in 0..n {
        let role = if i % 2 == 0 {
            ChatRole::User
        } else {
            ChatRole::Assistant
        };
        ids.push(
            chats
                .append(session.id, role, format!("메시지 {i}"), 3)
                .await
                .unwrap()
                .id,
        );
    }
    (chats, session.id, ids)
}

#[tokio::test]
async fn consolidation_run_lifecycle_and_hidden_summaries() {
    let f = Fixture::new().await;
    let (_chats, session, ids) = chat(&f, 6).await;
    let store = SqliteContextStore::new(f.db.clone());
    let memory = SqliteMemoryStore::new(f.db.clone());

    assert_eq!(store.active_generation(session).await.unwrap(), 1);
    assert_eq!(store.live_items(session).await.unwrap().len(), 6);
    assert_eq!(store.items_through(session, ids[3]).await.unwrap().len(), 4);
    assert_eq!(
        store
            .active_generation(Uuid::new_v4())
            .await
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );

    let run = store
        .create_run(session, 1, ConsolidationTrigger::Manual, ids[3], 100)
        .await
        .unwrap();
    assert_eq!(run.stage, ConsolidationStage::Started);
    // only one open run per session
    let err = store
        .create_run(session, 1, ConsolidationTrigger::Urgent, ids[3], 100)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Storage);
    assert_eq!(store.open_run(session).await.unwrap().unwrap().id, run.id);
    assert_eq!(store.open_runs().await.unwrap().len(), 1);

    let summaries = ConsolidationSummaries {
        run_id: run.id,
        session_id: session,
        generation: 1,
        compact: "요약".into(),
        compact_tokens: 2,
        covers_to_item: ids[3],
        handoff: "인계".into(),
        open_tasks: vec![json!({"goal": "x"})],
        model_id: None,
    };
    transact(&memory, move |tx| {
        tx.save_summaries(summaries.clone())?;
        tx.save_summaries(summaries) // idempotent by run id
    })
    .await
    .unwrap();
    // a run whose conversation was deleted meanwhile commits nothing
    let gone = transact(&memory, move |tx| {
        tx.set_run_stage(Uuid::new_v4(), ConsolidationStage::Committed.as_str(), None)
    })
    .await
    .unwrap_err();
    assert_eq!(gone.kind, ErrorKind::NotFound);
    let mut state = JsonMap::new();
    state.insert("extracted".into(), json!(2));
    let updated = store
        .update_run(
            run.id,
            RunUpdate {
                stage: Some(ConsolidationStage::Committed),
                state: Some(state.clone()),
                error: Some("x".repeat(3000)),
                attempt: true,
                ..RunUpdate::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.stage, ConsolidationStage::Committed);
    assert_eq!(updated.state, state);
    assert_eq!(updated.attempts, 1);
    assert_eq!(updated.error.as_ref().unwrap().chars().count(), 2000);

    // committed but not verified: the summaries exist but are not used
    let (summary, handoff) = store.run_summaries(run.id).await.unwrap();
    assert!(summary.is_some() && handoff.is_some());
    assert!(store.latest_summary(session).await.unwrap().is_none());
    assert!(store.latest_handoff(session).await.unwrap().is_none());
    assert_eq!(
        store.complete_run(run.id).await.unwrap_err().kind,
        ErrorKind::Storage
    );

    store
        .update_run(
            run.id,
            RunUpdate {
                stage: Some(ConsolidationStage::ContextVerified),
                tokens_after: Some(10),
                ..RunUpdate::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(store.complete_run(run.id).await.unwrap(), (4, 1, 2));
    assert_eq!(store.complete_run(run.id).await.unwrap(), (0, 1, 2));
    assert!(store.open_run(session).await.unwrap().is_none());
    assert_eq!(store.active_generation(session).await.unwrap(), 2);
    assert_eq!(store.live_items(session).await.unwrap().len(), 2);
    let summary = store.latest_summary(session).await.unwrap().unwrap();
    assert_eq!((summary.generation, summary.content.as_str()), (1, "요약"));
    let handoff = store.latest_handoff(session).await.unwrap().unwrap();
    assert_eq!(handoff.open_tasks, vec![json!({"goal": "x"})]);

    // a failed run is closed and leaves the context alone
    let run2 = store
        .create_run(session, 2, ConsolidationTrigger::Prepare, ids[5], 50)
        .await
        .unwrap();
    store.fail_run(run2.id, "gave up").await.unwrap();
    assert!(store.open_run(session).await.unwrap().is_none());
    let failed = store.run(run2.id).await.unwrap().unwrap();
    assert_eq!(failed.stage, ConsolidationStage::Failed);
    assert_eq!(failed.error.as_deref(), Some("gave up"));
    assert_eq!(
        store.complete_run(Uuid::new_v4()).await.unwrap_err().kind,
        ErrorKind::NotFound
    );
    f.db.stop().await.unwrap();
}

/// `memory.retention_days`: a summary goes when the last message it was written from goes.
#[tokio::test]
async fn retention_erases_summaries_with_their_messages() {
    let f = Fixture::new().await;
    let (_chats, session, ids) = chat(&f, 6).await;
    let store = SqliteContextStore::new(f.db.clone());
    let memory = SqliteMemoryStore::new(f.db.clone());
    assert_eq!(store.active_generation(session).await.unwrap(), 1);
    let run = store
        .create_run(session, 1, ConsolidationTrigger::Manual, ids[3], 100)
        .await
        .unwrap();
    let summaries = ConsolidationSummaries {
        run_id: run.id,
        session_id: session,
        generation: 1,
        compact: "비밀 요약".into(),
        compact_tokens: 2,
        covers_to_item: ids[3],
        handoff: "비밀 인계".into(),
        open_tasks: Vec::new(),
        model_id: None,
    };
    let mut state = JsonMap::new();
    state.insert("summary".into(), json!("비밀 요약"));
    transact(&memory, move |tx| {
        tx.save_summaries(summaries)?;
        tx.set_run_stage(run.id, ConsolidationStage::Committed.as_str(), Some(state))
    })
    .await
    .unwrap();
    let age = |last: i64| {
        format!("UPDATE memory_items SET created_at = '2020-01-01T00:00:00.000000+00:00' WHERE id <= {last}")
    };
    let prune = || {
        let cutoff = Timestamp::now().plus_seconds(-86_400.0);
        memory.erase(
            ErasureTarget::Retention,
            None,
            "system:retention",
            None,
            Some(cutoff),
        )
    };

    // The run is still open: its summaries are needed to finish it.
    f.exec(age(ids[2])).await.unwrap();
    assert_eq!(prune().await.unwrap().removed["summaries"], 0);
    let verified = RunUpdate {
        stage: Some(ConsolidationStage::ContextVerified),
        ..RunUpdate::default()
    };
    store.update_run(run.id, verified).await.unwrap();
    store.complete_run(run.id).await.unwrap();

    // One message it covers is still kept, and so is the summary.
    assert_eq!(prune().await.unwrap().removed["summaries"], 0);
    assert!(store.latest_summary(session).await.unwrap().is_some());

    f.exec(age(ids[3])).await.unwrap();
    let removed = prune().await.unwrap().removed;
    assert_eq!((removed["chat_messages"], removed["summaries"]), (1, 2));
    assert!(store.latest_summary(session).await.unwrap().is_none());
    assert!(store.latest_handoff(session).await.unwrap().is_none());
    assert!(store.run(run.id).await.unwrap().unwrap().state.is_empty());
    // The newer messages and the conversation itself go on.
    assert_eq!(store.live_items(session).await.unwrap().len(), 2);
    assert_eq!(store.active_generation(session).await.unwrap(), 2);
    f.db.stop().await.unwrap();
}

// --------------------------------------------------------------------------- chat

#[tokio::test]
async fn chat_store_history_retire_and_sessions() {
    let f = Fixture::new().await;
    let (chats, session, ids) = chat(&f, 5).await;
    let history = chats.history(session, 3, false).await.unwrap();
    assert_eq!(
        history.iter().map(|r| r.id).collect::<Vec<_>>(),
        ids[2..].to_vec()
    );
    assert_eq!(history[0].role, ChatRole::User);
    assert_eq!(chats.retire(session, ids[1]).await.unwrap(), 2);
    assert_eq!(chats.history(session, 50, true).await.unwrap().len(), 3);
    assert_eq!(chats.history(session, 50, false).await.unwrap().len(), 5);

    chats
        .set_token_counts(HashMap::from([(ids[4], 42)]))
        .await
        .unwrap();
    let last = chats.history(session, 1, false).await.unwrap();
    assert_eq!(last[0].token_count, 42);

    // every chat message is archived as an immutable event
    let memory = SqliteMemoryStore::new(f.db.clone());
    let events = memory.session_events(session, None, 0, 500).await.unwrap();
    assert_eq!(events.len(), 5);
    assert_eq!(events[0].event_uid, format!("item:{}", ids[0]));

    let info = chats.session(session).await.unwrap().unwrap();
    assert_eq!(info.message_count, 5);
    assert_eq!(info.title.as_deref(), Some("pytest"));
    let other = chats.create_session(None).await.unwrap();
    assert_eq!(chats.latest_session().await.unwrap().unwrap().id, other.id);
    assert_eq!(chats.sessions(10).await.unwrap().len(), 2);
    let renamed = chats
        .rename_session(session, Some("새 이름".into()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(renamed.title.as_deref(), Some("새 이름"));
    assert!(chats
        .rename_session(Uuid::new_v4(), None)
        .await
        .unwrap()
        .is_none());
    let stats = chats.stats().await.unwrap();
    assert_eq!((stats.sessions, stats.messages), (2, 5));
    assert!(stats.database_bytes > 0);
    f.db.stop().await.unwrap();
}

// --------------------------------------------------------------------------- agent

#[tokio::test]
async fn interrupted_agent_task_survives_restart() {
    let mut f = Fixture::new().await;
    let chats = SqliteChatStore::new(f.db.clone());
    let session = chats.create_session(Some("pytest".into())).await.unwrap();
    let agents = SqliteAgentStore::new(f.db.clone());
    let record = agents
        .create(
            Some(session.id),
            "메모를 남겨줘".into(),
            vec!["working_memory_set".into()],
            5,
            "chat".into(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(record.status, AgentTaskStatus::Queued);
    assert_eq!(record.allowed_tools, vec!["working_memory_set".to_string()]);
    agents
        .set_status(record.id, AgentTaskStatus::Running, StatusChange::default())
        .await
        .unwrap();
    let seq = agents
        .begin_step(
            record.id,
            AgentPhase::Execute,
            Some("working_memory_set".into()),
            json!({"key": "note", "value": "x"}),
        )
        .await
        .unwrap();
    assert_eq!(seq, 1);
    // as far as the database knows, the task was running when the core went away
    f.restart().await;

    let agents = SqliteAgentStore::new(f.db.clone());
    assert_eq!(agents.recover().await.unwrap(), (1, 1));
    let tasks = agents
        .list(Some(vec![AgentTaskStatus::Interrupted]), 50)
        .await
        .unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].id, record.id);
    assert_eq!(tasks[0].tool_calls, 1);
    let detail = agents.detail(record.id).await.unwrap().unwrap();
    let step = detail.steps.last().unwrap();
    assert_eq!(step.status, StepStatus::UnknownOutcome);
    assert_eq!(step.error_code.as_deref(), Some("INTERRUPTED"));
    assert_eq!(step.arguments, json!({"key": "note", "value": "x"}));
    assert_eq!(step.output, json!(null));

    let cancelled = agents
        .set_status(
            record.id,
            AgentTaskStatus::Cancelled,
            StatusChange::default(),
        )
        .await
        .unwrap();
    assert_eq!(cancelled.status, AgentTaskStatus::Cancelled);
    assert!(cancelled.finished_at.is_some());
    // a terminal status is final
    let still = agents
        .set_status(
            record.id,
            AgentTaskStatus::Running,
            StatusChange {
                resumed: true,
                ..StatusChange::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(still.status, AgentTaskStatus::Cancelled);
    assert_eq!(still.resume_count, 0);
    assert_eq!(
        agents
            .set_status(
                Uuid::new_v4(),
                AgentTaskStatus::Running,
                StatusChange::default()
            )
            .await
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
    f.db.stop().await.unwrap();
}

#[tokio::test]
async fn agent_steps_and_counters() {
    let f = Fixture::new().await;
    let agents = SqliteAgentStore::new(f.db.clone());
    let task = agents
        .create(None, "goal".into(), vec![], 5, "pytest".into(), None)
        .await
        .unwrap();
    let plan = agents
        .begin_step(task.id, AgentPhase::Plan, None, json!(null))
        .await
        .unwrap();
    agents
        .finish_step(
            task.id,
            plan,
            StepStatus::Completed,
            json!({"ok": true}),
            None,
        )
        .await
        .unwrap();
    agents.mark_tainted(task.id).await.unwrap();
    let done = agents
        .set_status(
            task.id,
            AgentTaskStatus::Succeeded,
            StatusChange {
                answer: Some("답".into()),
                ..StatusChange::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(done.step_count, 1);
    assert!(done.tainted);
    assert_eq!(done.answer.as_deref(), Some("답"));
    let detail = agents.detail(task.id).await.unwrap().unwrap();
    assert_eq!(detail.steps[0].arguments, json!(null));
    assert_eq!(detail.steps[0].output, json!({"ok": true}));
    assert_eq!(detail.steps[0].status, StepStatus::Completed);
    assert!(agents.get(Uuid::new_v4()).await.unwrap().is_none());
    assert_eq!(agents.list(None, 10).await.unwrap().len(), 1);
    f.db.stop().await.unwrap();
}

#[tokio::test]
async fn agent_task_is_linked_to_a_scheduled_run_once() {
    let f = Fixture::new().await;
    let agents = SqliteAgentStore::new(f.db.clone());
    let run_id = Uuid::new_v4();
    let task = agents
        .create(
            None,
            "goal".into(),
            vec![],
            5,
            "scheduler".into(),
            Some(run_id),
        )
        .await
        .unwrap();
    assert_eq!(task.scheduler_run_id, Some(run_id));
    assert_eq!(
        agents.find_by_scheduler_run(run_id).await.unwrap(),
        Some(task.id)
    );
    assert_eq!(
        agents.find_by_scheduler_run(Uuid::new_v4()).await.unwrap(),
        None
    );
    // The link is internal: it does not change the IPC record.
    let json = serde_json::to_value(&task).unwrap();
    assert!(json.get("scheduler_run_id").is_none());
    // One agent task per scheduled run (partial UNIQUE index).
    assert!(agents
        .create(
            None,
            "dup".into(),
            vec![],
            5,
            "scheduler".into(),
            Some(run_id)
        )
        .await
        .is_err());
    // Tasks without a scheduled run stay unlinked.
    let plain = agents
        .create(None, "plain".into(), vec![], 5, "chat".into(), None)
        .await
        .unwrap();
    assert_eq!(plain.scheduler_run_id, None);
    f.db.stop().await.unwrap();
}

// --------------------------------------------------------------------------- notifications

fn note(kind: UINotificationKind, approval: Option<Uuid>) -> NewUINotification {
    let mut n = NewUINotification::new(kind, "Task finished", "요약해줘");
    n.approval_id = approval;
    n.level = NotificationLevel::Info;
    n
}

#[tokio::test]
async fn notification_outbox() {
    let f = Fixture::new().await;
    let outbox = SqliteNotificationOutbox::new(f.db.clone());
    assert_eq!(outbox.last_seq().await.unwrap(), 0);
    let now = Timestamp::now();
    let approval = Uuid::new_v4();
    let a = outbox
        .add(
            note(UINotificationKind::ApprovalRequired, Some(approval)),
            now,
            600,
        )
        .await
        .unwrap();
    let b = outbox
        .add(note(UINotificationKind::TaskUpdate, None), now, 600)
        .await
        .unwrap();
    assert!(b.seq > a.seq);
    assert!(!a.show_system_notification);
    assert_eq!(
        a.expires_at.inner() - a.created_at.inner(),
        Duration::seconds(600)
    );
    assert_eq!(outbox.last_seq().await.unwrap(), b.seq);

    let pending = outbox.pending(0, now, 10).await.unwrap();
    assert_eq!(
        pending.iter().map(|n| n.seq).collect::<Vec<_>>(),
        [a.seq, b.seq]
    );
    assert_eq!(pending[0], a);
    assert_eq!(outbox.pending(a.seq, now, 10).await.unwrap().len(), 1);
    outbox
        .mark_delivered(vec![a.seq, b.seq], now)
        .await
        .unwrap();
    outbox.mark_delivered(vec![], now).await.unwrap();

    assert_eq!(
        outbox.ack_for_approval(approval, now).await.unwrap(),
        vec![a.seq]
    );
    assert!(outbox
        .ack_for_approval(approval, now)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(outbox.ack(vec![a.seq, b.seq, b.seq], now).await.unwrap(), 1);
    assert_eq!(outbox.ack(vec![b.seq], now).await.unwrap(), 0);
    assert_eq!(outbox.ack(vec![], now).await.unwrap(), 0);
    assert!(outbox.pending(0, now, 10).await.unwrap().is_empty());

    // past the TTL a notification is no longer replayed
    let c = outbox
        .add(note(UINotificationKind::System, None), now, 600)
        .await
        .unwrap();
    let later = Timestamp::from(c.expires_at.inner() + Duration::seconds(1));
    assert!(outbox.pending(0, later, 10).await.unwrap().is_empty());

    // stored rows cannot be rewritten, only acknowledged
    let err = f
        .exec(format!(
            "UPDATE ui_notifications SET title = 'forged' WHERE seq = {}",
            c.seq
        ))
        .await
        .unwrap_err();
    assert!(matches!(err, rusqlite::Error::SqliteFailure(..)));
    f.exec(format!(
        "UPDATE ui_notifications SET acked_at = '{}' WHERE seq = {}",
        now.to_wire(),
        c.seq
    ))
    .await
    .unwrap();

    // acknowledged / expired rows are kept a day, then purged
    assert_eq!(outbox.purge(now).await.unwrap(), 0);
    let two_days = Timestamp::from(now.inner() + Duration::days(2));
    assert_eq!(outbox.purge(two_days).await.unwrap(), 3);
    assert_eq!(outbox.last_seq().await.unwrap(), c.seq);
    f.db.stop().await.unwrap();
}

// --------------------------------------------------------------------------- grants & models

#[tokio::test]
async fn permission_grants_persist_only_persistent_scope() {
    let f = Fixture::new().await;
    let grants = SqlitePermissionGrantStore::new(f.db.clone());
    let grant = PermissionGrant {
        id: Uuid::new_v4(),
        capability: Capability::BrowserAutomation,
        scope: GrantScope::Persistent,
        resource: Some("submit:https://example.com".into()),
        requester: "agent:pytest".into(),
        granted_at: Timestamp::now(),
        expires_at: None,
    };
    grants.add(grant.clone()).await.unwrap();
    let once = PermissionGrant {
        id: Uuid::new_v4(),
        scope: GrantScope::Once,
        ..grant.clone()
    };
    assert_eq!(
        grants.add(once).await.unwrap_err().kind,
        ErrorKind::Protocol
    );
    let listed = grants.list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, grant.id);
    assert_eq!(listed[0].capability, Capability::BrowserAutomation);
    assert!(grants.remove(grant.id).await.unwrap());
    assert!(!grants.remove(grant.id).await.unwrap());
    f.db.stop().await.unwrap();
}

#[tokio::test]
async fn model_registry() -> LaiResult<()> {
    let f = Fixture::new().await;
    let registry = SqliteModelRegistry::new(f.db.clone());
    registry
        .add("model-1", "/models/a.gguf", ModelFormat::Gguf, "pytest")
        .await?;
    // same id again: ignored
    registry
        .add("model-1", "/models/other.gguf", ModelFormat::Gguf, "pytest")
        .await?;
    let err = registry
        .add("model-2", "/models/a.gguf", ModelFormat::Gguf, "pytest")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Conflict);
    assert_eq!(err.details["path"], json!("/models/a.gguf"));
    registry
        .add("model-3", "/models/b", ModelFormat::Mlx, "pytest")
        .await?;
    assert_eq!(registry.paths().await?, ["/models/a.gguf", "/models/b"]);
    assert!(registry.remove("model-1").await?);
    assert!(!registry.remove("model-1").await?);
    assert_eq!(registry.paths().await?, ["/models/b"]);
    f.db.stop().await?;
    Ok(())
}

// ------------------------------------------------------------------ local-only (migration 0011)

#[tokio::test]
async fn a_local_only_conversation_marks_its_tasks_and_memories_for_good() {
    let f = Fixture::new().await;
    let chats = SqliteChatStore::new(f.db.clone());
    let agents = SqliteAgentStore::new(f.db.clone());
    let memories = SqliteMemoryStore::new(f.db.clone());
    let (private, open) = (
        chats.create_session(None).await.unwrap(),
        chats.create_session(None).await.unwrap(),
    );
    assert!(!private.local_only && !open.local_only);
    let before = remember(&memories, private.id, "saved before the mark").await;
    let other = remember(&memories, open.id, "from another conversation").await;
    let running = agents
        .create(Some(private.id), "goal".into(), vec![], 5, "t".into(), None)
        .await
        .unwrap();
    assert!(!running.local_only);

    chats.mark_local_only(private.id).await.unwrap();
    chats.mark_local_only(private.id).await.unwrap(); // again: nothing changes
    assert!(chats.session(private.id).await.unwrap().unwrap().local_only);
    assert!(!chats.session(open.id).await.unwrap().unwrap().local_only);
    assert!(agents.get(running.id).await.unwrap().unwrap().local_only);
    // Tasks and memories made in it afterwards are marked as they are written.
    let later = agents
        .create(Some(private.id), "goal".into(), vec![], 5, "t".into(), None)
        .await
        .unwrap();
    assert!(later.local_only);
    let after = remember(&memories, private.id, "saved after the mark").await;
    let local = |uid| {
        let memories = &memories;
        async move { memories.get(uid).await.unwrap().unwrap().local_only }
    };
    assert!(local(before).await && local(after).await);
    assert!(!local(other).await);
    // One way, whatever writes to the tables.
    for table in ["memory_sessions", "agent_tasks", "memories"] {
        assert!(
            f.exec(format!(
                "UPDATE {table} SET local_only = 0 WHERE local_only = 1"
            ))
            .await
            .is_err(),
            "{table}"
        );
    }
    assert!(chats
        .mark_local_only(Uuid::new_v4())
        .await
        .is_err_and(|e| e.is(ErrorKind::NotFound)));
}

#[tokio::test]
async fn a_task_that_turns_local_only_takes_its_conversation_along() {
    let f = Fixture::new().await;
    let chats = SqliteChatStore::new(f.db.clone());
    let agents = SqliteAgentStore::new(f.db.clone());
    let memories = SqliteMemoryStore::new(f.db.clone());
    let session = chats.create_session(None).await.unwrap();
    let task = agents
        .create(Some(session.id), "goal".into(), vec![], 5, "t".into(), None)
        .await
        .unwrap();
    let alone = agents
        .create(None, "no conversation".into(), vec![], 5, "t".into(), None)
        .await
        .unwrap();
    let event = |task_id| {
        let mut e = NewArchiveEvent::new(
            format!("test:{}", Uuid::new_v4()),
            ArchiveKind::ToolResult,
            Trust::Tool,
            "result",
        );
        e.task_id = Some(task_id);
        e
    };
    let events = memories
        .archive(vec![event(task.id), event(alone.id)])
        .await
        .unwrap();
    assert!(!memories.any_local_only(vec![events[0].id]).await.unwrap());
    agents.mark_local_only(task.id).await.unwrap();
    assert!(chats.session(session.id).await.unwrap().unwrap().local_only);
    assert!(memories
        .any_local_only(vec![events[1].id, events[0].id])
        .await
        .unwrap());
    assert!(!memories.any_local_only(vec![events[1].id]).await.unwrap());
    assert!(!agents.get(alone.id).await.unwrap().unwrap().local_only);
}

#[tokio::test]
async fn an_automatic_title_never_replaces_one() {
    let f = Fixture::new().await;
    let chats = SqliteChatStore::new(f.db.clone());
    let s = chats.create_session(None).await.unwrap();
    assert!(chats.set_auto_title(s.id, "first".into()).await.unwrap());
    assert!(!chats.set_auto_title(s.id, "second".into()).await.unwrap());
    let now = chats.session(s.id).await.unwrap().unwrap();
    assert_eq!(now.title.as_deref(), Some("first"));
    assert_eq!(now.updated_at, s.updated_at);
}
