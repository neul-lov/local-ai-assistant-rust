//! Phase 8.5: the embedding worker (evictable lease in the 15 GB budget), the batch reindexer
//! (resumable, cancellable, yielding) and Korean hybrid (FTS5 + vector, RRF) memory search, over the
//! real SQLite memory store and a scripted embedding engine.

mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use uuid::Uuid;

use lai_application::embedding::{
    embedding_lease_bytes, query_instruction, EmbeddingConfig, EmbeddingService,
};
use lai_application::embedding_reindex::{EmbeddingReindexer, ReindexConfig};
use lai_application::memory::ModelMemoryGovernor;
use lai_application::memory_manager::MemoryManager;
use lai_contracts::base::Timestamp;
use lai_contracts::components::embeddings::{
    EmbeddingCoverage, EmbeddingIndexStore, EmbeddingModelInfo, EmbeddingReindexJob, EmbeddingWork,
    EmbeddingWorkerState, ReindexJobStatus,
};
use lai_contracts::components::governor::PressureLevel;
use lai_contracts::components::memory::*;
use lai_contracts::components::model_runtime::{
    ChatMessage, ChunkStream, EngineExit, EngineHost, EngineHostFactory, EngineInfo,
    EngineLoadSpec, ExitHandler, GenerationRequest, MODEL_MEMORY_HARD_CAP_BYTES,
};
use lai_contracts::components::resources::{ResourceKind, ResourceReservationRequest};
use lai_contracts::config::DatabaseConfig;
use lai_contracts::errors::{ErrorCode, LaiError, LaiResult};
use lai_infra_db::{SqliteDatabase, SqliteMemoryStore};

use common::{FakeProbe, MemAudit, GB};

const MB: i64 = 1_000_000;

// --------------------------------------------------------------------------- scripted engine

/// Words that mean the same thing (Korean paraphrases): each group is one vector direction.
const CONCEPTS: &[&[&str]] = &[
    &["바닷가", "해변", "바다"],
    &["서핑", "파도타기"],
    &["매운", "맵", "얼큰"],
    &["강아지", "반려견", "멍멍이"],
    &["커피", "아메리카노", "카페"],
    &["출근", "회사", "직장"],
    &["자전거", "라이딩"],
    &["생일", "태어난"],
];

fn fake_vector(text: &str, dim: usize) -> Vec<f64> {
    let lowered = text.to_lowercase();
    let mut v = vec![0.0; dim];
    for (i, group) in CONCEPTS.iter().enumerate() {
        if group.iter().any(|w| lowered.contains(w)) {
            v[i] += 4.0;
        }
    }
    let compact: Vec<char> = lowered.chars().filter(|c| !c.is_whitespace()).collect();
    let span = dim - CONCEPTS.len();
    for pair in compact.windows(2) {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for c in pair {
            h = (h ^ *c as u64).wrapping_mul(0x0100_0000_01b3);
        }
        v[CONCEPTS.len() + (h % span as u64) as usize] += 0.5;
    }
    v
}

#[derive(Default)]
struct Engine {
    loads: AtomicUsize,
    kills: Mutex<Vec<String>>,
    texts: AtomicUsize,
    batches: AtomicUsize,
    resident: AtomicI64,
    embed_delay_ms: AtomicI64,
    fail_embed: AtomicBool,
    next_pid: AtomicI64,
    live: Mutex<HashMap<i64, Arc<AtomicBool>>>,
    load_specs: Mutex<Vec<EngineLoadSpec>>,
    /// Runs once inside `EngineHostFactory::create` (between the worker's reservation and its
    /// start), to stage a chat model reservation at that moment.
    on_create: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Engine {
    fn live_workers(&self) -> usize {
        self.live
            .lock()
            .unwrap()
            .values()
            .filter(|a| a.load(Ordering::SeqCst))
            .count()
    }
}

struct Host {
    engine: Arc<Engine>,
    pid: i64,
    alive: Arc<AtomicBool>,
    dim: Mutex<usize>,
    exit: Mutex<Option<ExitHandler>>,
}

#[async_trait]
impl EngineHost for Host {
    fn pid(&self) -> Option<i64> {
        Some(self.pid)
    }
    fn alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }
    async fn load(&self, spec: EngineLoadSpec) -> LaiResult<EngineInfo> {
        assert!(
            spec.embedding,
            "the embedding worker loads in embedding mode"
        );
        self.engine.loads.fetch_add(1, Ordering::SeqCst);
        let dim: usize = if spec.path.contains("64") { 64 } else { 32 };
        *self.dim.lock().unwrap() = dim;
        self.engine.load_specs.lock().unwrap().push(spec.clone());
        self.alive.store(true, Ordering::SeqCst);
        self.engine
            .live
            .lock()
            .unwrap()
            .insert(self.pid, self.alive.clone());
        Ok(EngineInfo {
            pid: self.pid,
            load_seconds: 0.01,
            context_length: spec.context_length,
            constrains_json: false,
            dimensions: Some(dim as i64),
            pooling: Some("last".into()),
        })
    }
    async fn generate(&self, _request: GenerationRequest) -> LaiResult<ChunkStream> {
        Err(LaiError::model("embedding worker"))
    }
    async fn cancel(&self, _generation_id: Uuid) {}
    async fn count_tokens(&self, _messages: Vec<ChatMessage>) -> LaiResult<i64> {
        Ok(0)
    }
    async fn count_texts(&self, texts: Vec<String>) -> LaiResult<Vec<i64>> {
        Ok(vec![0; texts.len()])
    }
    async fn embed(&self, texts: Vec<String>) -> LaiResult<Vec<Vec<f64>>> {
        if !self.alive() {
            return Err(LaiError::model_crashed("the engine is not running"));
        }
        let delay = self.engine.embed_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay as u64)).await;
        }
        if !self.alive() {
            return Err(LaiError::model_crashed("the engine is not running"));
        }
        if self.engine.fail_embed.load(Ordering::SeqCst) {
            return Err(LaiError::model("the engine could not embed the texts"));
        }
        self.engine.batches.fetch_add(1, Ordering::SeqCst);
        self.engine.texts.fetch_add(texts.len(), Ordering::SeqCst);
        let dim = *self.dim.lock().unwrap();
        Ok(texts.iter().map(|t| fake_vector(t, dim)).collect())
    }
    async fn shutdown(&self, _timeout: f64) {
        if self.alive.swap(false, Ordering::SeqCst) {
            if let Some(handler) = self.exit.lock().unwrap().as_ref() {
                handler(EngineExit {
                    pid: self.pid,
                    returncode: Some(0),
                    expected: true,
                    detail: "unloaded".into(),
                });
            }
        }
    }
    fn kill(&self, reason: &str) {
        self.engine.kills.lock().unwrap().push(reason.to_string());
        if self.alive.swap(false, Ordering::SeqCst) {
            if let Some(handler) = self.exit.lock().unwrap().as_ref() {
                handler(EngineExit {
                    pid: self.pid,
                    returncode: Some(-9),
                    expected: true,
                    detail: reason.into(),
                });
            }
        }
    }
    fn resident_bytes(&self) -> Option<i64> {
        self.alive()
            .then(|| self.engine.resident.load(Ordering::SeqCst))
    }
    fn set_exit_handler(&self, handler: ExitHandler) {
        *self.exit.lock().unwrap() = Some(handler);
    }
}

struct Factory(Arc<Engine>);

impl EngineHostFactory for Factory {
    fn create(&self) -> Arc<dyn EngineHost> {
        if let Some(hook) = self.0.on_create.lock().unwrap().take() {
            hook();
        }
        Arc::new(Host {
            engine: self.0.clone(),
            pid: 50_000 + self.0.next_pid.fetch_add(1, Ordering::SeqCst),
            alive: Arc::new(AtomicBool::new(false)),
            dim: Mutex::new(32),
            exit: Mutex::new(None),
        })
    }
}

// --------------------------------------------------------------------------- fixture

fn model(id: &str, dim: i64) -> EmbeddingModelInfo {
    EmbeddingModelInfo {
        id: id.into(),
        path: format!("/models/embeddings/{id}.gguf"),
        size_bytes: 640 * MB,
        architecture: "qwen3".into(),
        dimensions: dim,
        context_length: 32_768,
        pooling: Some("last".into()),
    }
}

struct Knobs {
    enabled: AtomicBool,
    model_id: Mutex<String>,
    models: Mutex<Vec<EmbeddingModelInfo>>,
    generating: AtomicBool,
    pressure: Mutex<PressureLevel>,
    chat_measured: AtomicI64,
}

impl Default for Knobs {
    fn default() -> Self {
        Self {
            enabled: AtomicBool::new(true),
            model_id: Mutex::new("qwen3-embedding-0.6b".into()),
            models: Mutex::new(vec![
                model("qwen3-embedding-0.6b-q8_0", 32),
                model("bge-m3-q8_0-dim64", 64),
            ]),
            generating: AtomicBool::new(false),
            pressure: Mutex::new(PressureLevel::Nominal),
            chat_measured: AtomicI64::new(0),
        }
    }
}

struct Fx {
    _dir: tempfile::TempDir,
    db: Arc<SqliteDatabase>,
    store: Arc<SqliteMemoryStore>,
    engine: Arc<Engine>,
    knobs: Arc<Knobs>,
    governor: Arc<ModelMemoryGovernor>,
    service: Arc<EmbeddingService>,
    manager: MemoryManager,
    reindexer: Arc<EmbeddingReindexer>,
    user: Principal,
}

fn resolve(models: &[EmbeddingModelInfo], id: &str) -> Option<EmbeddingModelInfo> {
    let id = id.to_lowercase();
    models
        .iter()
        .find(|m| m.id == id || m.id.starts_with(&format!("{id}-")))
        .cloned()
}

fn config() -> EmbeddingConfig {
    EmbeddingConfig {
        sample_interval: Duration::from_millis(20),
        idle_unload: Duration::from_secs(600),
        batch_size: 8,
        ..EmbeddingConfig::default()
    }
}

impl Fx {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(SqliteDatabase::new(
            dir.path().join("lai.sqlite3"),
            dir.path().join("backups"),
            dir.path().join("quarantine"),
            DatabaseConfig::default(),
        ));
        db.start().await.unwrap();
        Self::on(
            dir,
            db,
            Arc::new(Engine::default()),
            Arc::new(Knobs::default()),
        )
        .await
    }

    /// A second "core" over the same database (restart).
    async fn restart(self) -> Self {
        self.reindexer.shutdown().await;
        self.service.unload("shutdown").await;
        let Fx {
            _dir,
            db,
            engine,
            knobs,
            ..
        } = self;
        Self::on(_dir, db, engine, knobs).await
    }

    async fn on(
        dir: tempfile::TempDir,
        db: Arc<SqliteDatabase>,
        engine: Arc<Engine>,
        knobs: Arc<Knobs>,
    ) -> Self {
        let store = Arc::new(SqliteMemoryStore::new(db.clone()));
        let k = knobs.clone();
        let governor = Arc::new(
            ModelMemoryGovernor::new(
                Arc::new(|| MODEL_MEMORY_HARD_CAP_BYTES),
                Arc::new(FakeProbe),
            )
            .with_measured(Arc::new(move || {
                let v = k.chat_measured.load(Ordering::SeqCst);
                (v > 0).then_some(v)
            })),
        );
        let (k1, k2, k3, k4) = (knobs.clone(), knobs.clone(), knobs.clone(), knobs.clone());
        let service = EmbeddingService::new(
            governor.clone(),
            Arc::new(Factory(engine.clone())),
            Arc::new(move || k1.models.lock().unwrap().clone()),
            Arc::new(resolve),
            Arc::new(move || k2.enabled.load(Ordering::SeqCst)),
            Arc::new(move || k3.model_id.lock().unwrap().clone()),
            Arc::new(move || *k4.pressure.lock().unwrap()),
            config(),
        );
        let manager = MemoryManager::new(store.clone(), Arc::new(MemAudit::default()))
            .with_embedder(service.clone());
        let (k5, k6) = (knobs.clone(), knobs.clone());
        let reindexer = EmbeddingReindexer::new(
            service.clone(),
            store.clone(),
            Arc::new(move || k5.generating.load(Ordering::SeqCst)),
            Arc::new(move || *k6.pressure.lock().unwrap()),
            ReindexConfig {
                batch_size: 5,
                pause_poll: Duration::from_millis(20),
                max_failed_batches: 2,
            },
        );
        Fx {
            _dir: dir,
            db,
            store,
            engine,
            knobs,
            governor,
            service,
            manager,
            reindexer,
            user: Principal {
                kind: PrincipalKind::User,
                name: "ui".into(),
                session_id: None,
                task_id: None,
            },
        }
    }

    fn refresh(&self) {
        self.service.refresh_models();
    }

    async fn remember(&self, content: &str) -> MemoryRecord {
        self.manager
            .remember(
                MemoryProposal::new(MemoryKind::Semantic, "user", content),
                self.user.clone(),
                "remember",
            )
            .await
            .unwrap()
            .memory
            .unwrap()
    }

    async fn search(&self, text: &str, limit: i64) -> Vec<MemoryHit> {
        self.manager
            .search(
                MemoryQuery {
                    text: text.into(),
                    limit,
                    ..MemoryQuery::default()
                },
                &self.user,
            )
            .await
            .unwrap()
    }

    async fn vector_rows(&self) -> Vec<(i64, String, i64)> {
        self.db
            .run(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT memory_id, model, dim FROM memory_embeddings ORDER BY memory_id",
                    )
                    .unwrap();
                let rows = stmt
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .unwrap()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap();
                Ok(rows)
            })
            .await
            .unwrap()
    }

    async fn coverage(&self) -> (i64, i64, i64) {
        let m = self.service.resolved_model().unwrap();
        let c = self.store.coverage(&m.id, m.dimensions).await.unwrap();
        (c.eligible, c.indexed, c.stale)
    }

    fn assert_within_budget(&self) {
        let budget = self.governor.budget_bytes();
        assert!(budget <= MODEL_MEMORY_HARD_CAP_BYTES);
        assert!(
            self.governor.reserved_bytes() <= budget,
            "reserved {} > budget {budget}",
            self.governor.reserved_bytes()
        );
    }
}

async fn eventually(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

const KOREAN_SET: &[&str] = &[
    "사용자는 주말마다 바닷가에서 서핑을 즐긴다",
    "사용자는 매운 음식을 전혀 못 먹는다",
    "사용자의 반려견 이름은 콩이다",
    "사용자는 아침마다 아메리카노를 마신다",
    "사용자는 지하철로 출근한다",
    "사용자는 주말에 한강에서 자전거를 탄다",
    "사용자의 생일은 3월 14일이다",
    "사용자는 파이썬과 러스트로 개발한다",
];

// --------------------------------------------------------------------------- hybrid search

#[tokio::test]
async fn korean_paraphrases_that_fts_misses_are_found_by_the_vector_path() {
    let fx = Fx::new().await;
    for text in KOREAN_SET {
        fx.remember(text).await;
    }
    assert_eq!(
        fx.coverage().await,
        (8, 8, 0),
        "every memory embedded on write"
    );

    // Paraphrase queries sharing no word with their memory.
    let cases = [
        ("해변 파도타기 취미", 0),
        ("얼큰한 요리 괜찮아?", 1),
        ("멍멍이는 뭐라고 불러?", 2),
        ("카페 음료 취향", 3),
        ("직장 가는 방법", 4),
        ("라이딩 장소", 5),
        ("태어난 날", 6),
    ];
    let fts_only = MemoryManager::new(fx.store.clone(), Arc::new(MemAudit::default()));
    let mut fts_hits: Vec<&str> = Vec::new();
    let mut hybrid_hits = 0;
    for (query, expected) in cases {
        let fts = fts_only
            .search(
                MemoryQuery {
                    text: query.into(),
                    limit: 3,
                    ..MemoryQuery::default()
                },
                &fx.user,
            )
            .await
            .unwrap();
        if fts
            .first()
            .is_some_and(|h| h.memory.content == KOREAN_SET[expected])
        {
            fts_hits.push(query);
        }
        let hits = fx.search(query, 3).await;
        assert_eq!(
            hits[0].memory.content, KOREAN_SET[expected],
            "query {query}"
        );
        assert_ne!(hits[0].method, RetrievalMethod::Fts);
        hybrid_hits += 1;
    }
    assert!(fts_hits.is_empty(), "FTS5 alone found {fts_hits:?}");
    assert_eq!(hybrid_hits, cases.len());
}

#[tokio::test]
async fn a_query_matched_by_both_paths_is_hybrid_and_ranks_first() {
    let fx = Fx::new().await;
    for text in KOREAN_SET {
        fx.remember(text).await;
    }
    // "콩" is an FTS hit for the dog memory and "반려견" its vector concept.
    let hits = fx.search("반려견 콩", 3).await;
    assert_eq!(hits[0].memory.content, KOREAN_SET[2]);
    assert_eq!(hits[0].method, RetrievalMethod::Hybrid);
    // RRF: a memory ranked by both lists beats one ranked first by only one of them.
    let both = fx.search("주말 바닷가 서핑", 3).await;
    assert_eq!(both[0].memory.content, KOREAN_SET[0]);
    assert_eq!(both[0].method, RetrievalMethod::Hybrid);
    assert!(both.windows(2).all(|w| w[0].score >= w[1].score));
}

#[tokio::test]
async fn queries_carry_the_qwen3_instruction_and_documents_do_not() {
    assert!(query_instruction("qwen3-embedding-0.6b-q8_0").is_some());
    assert!(query_instruction("bge-m3-q8_0").is_none());
}

#[tokio::test]
async fn switched_off_or_missing_model_falls_back_to_fts_only() {
    let fx = Fx::new().await;
    fx.knobs.enabled.store(false, Ordering::SeqCst);
    fx.remember(KOREAN_SET[0]).await;
    assert!(fx.vector_rows().await.is_empty());
    assert_eq!(
        fx.engine.loads.load(Ordering::SeqCst),
        0,
        "no worker while switched off"
    );
    let hits = fx.search("서핑", 3).await;
    assert_eq!(hits[0].method, RetrievalMethod::Fts);
    assert_eq!(fx.service.status().state, EmbeddingWorkerState::Disabled);

    fx.knobs.enabled.store(true, Ordering::SeqCst);
    *fx.knobs.model_id.lock().unwrap() = "e5-large".into();
    fx.refresh();
    assert_eq!(fx.service.status().state, EmbeddingWorkerState::Unavailable);
    let err = fx.reindexer.start(false).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
}

// --------------------------------------------------------------------------- the lease

#[tokio::test]
async fn the_worker_holds_an_evictable_lease_and_yields_to_the_chat_model() {
    let fx = Fx::new().await;
    fx.remember(KOREAN_SET[0]).await;
    let status = fx.service.status();
    assert_eq!(status.state, EmbeddingWorkerState::Ready);
    let model = fx.service.resolved_model().unwrap();
    let lease = embedding_lease_bytes(&model, 2048, config().overhead_bytes);
    assert_eq!(status.lease_bytes, lease);
    assert_eq!(fx.governor.evictable_bytes(), lease);
    let snapshot = fx.governor.snapshot().await;
    assert!(snapshot
        .leases
        .iter()
        .any(|l| l.owner.starts_with("embedding:") && l.memory_bytes == lease));

    // A chat model that needs nearly the whole 15 GB: the worker is evicted first.
    let budget = fx.governor.budget_bytes();
    let chat = fx
        .governor
        .reserve(vec![ResourceReservationRequest {
            owner: "model:qwen3.5-9b".into(),
            kind: ResourceKind::ModelWeights,
            memory_bytes: budget - 100 * MB,
        }])
        .await
        .unwrap();
    fx.assert_within_budget();
    assert_eq!(fx.engine.live_workers(), 0, "the worker process was killed");
    assert!(fx.engine.kills.lock().unwrap()[0].contains("chat model"));
    let status = fx.service.status();
    assert_eq!(status.state, EmbeddingWorkerState::Evicted);
    assert_eq!(status.lease_bytes, 0);
    assert_eq!(status.evictions, 1);
    assert_eq!(fx.governor.evictable_bytes(), 0);

    // While the chat model holds the budget the worker is denied — and evicts nothing.
    let memory = fx.remember(KOREAN_SET[1]).await; // the memory itself is saved
    assert_eq!(fx.engine.live_workers(), 0);
    assert_eq!(fx.governor.reserved_bytes(), budget - 100 * MB);
    assert_eq!(
        fx.coverage().await,
        (2, 1, 1),
        "the new memory waits for a reindex"
    );
    assert!(fx.manager.get(memory.uid, &fx.user).await.is_ok());
    // Search still works (FTS5), the vector path is skipped quietly.
    let hits = fx.search("매운 음식", 3).await;
    assert_eq!(hits[0].memory.uid, memory.uid);

    // The chat model unloads: the worker comes back on demand and the reindex catches up.
    fx.governor
        .release(&chat.iter().map(|l| l.id).collect::<Vec<_>>())
        .await;
    let job = fx.reindexer.start(false).await.unwrap();
    assert_eq!(job.total, 1);
    fx.reindexer.wait_idle().await;
    assert_eq!(fx.coverage().await, (2, 2, 0));
    assert_eq!(fx.service.status().state, EmbeddingWorkerState::Ready);
    fx.assert_within_budget();
}

#[tokio::test]
async fn a_chat_reservation_that_cannot_fit_anyway_evicts_nothing() {
    let fx = Fx::new().await;
    fx.remember(KOREAN_SET[0]).await;
    let err = fx
        .governor
        .reserve(vec![ResourceReservationRequest {
            owner: "model:huge".into(),
            kind: ResourceKind::ModelWeights,
            memory_bytes: fx.governor.budget_bytes() + 1,
        }])
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::MemoryCapExceeded);
    assert_eq!(fx.engine.live_workers(), 1);
    assert_eq!(fx.service.status().state, EmbeddingWorkerState::Ready);
    assert_eq!(fx.service.evictions(), 0);
}

#[tokio::test]
async fn the_worker_never_reserves_past_the_budget() {
    let fx = Fx::new().await;
    let budget = fx.governor.budget_bytes();
    let _chat = fx
        .governor
        .reserve(vec![ResourceReservationRequest {
            owner: "model:chat".into(),
            kind: ResourceKind::ModelWeights,
            memory_bytes: budget - 500 * MB, // less room than the worker's lease
        }])
        .await
        .unwrap();
    let err = fx.service.embed(vec!["안녕".into()]).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::MemoryCapExceeded);
    assert_eq!(fx.engine.loads.load(Ordering::SeqCst), 0);
    fx.assert_within_budget();
}

#[tokio::test]
async fn measured_memory_over_the_budget_evicts_the_worker_not_the_chat_model() {
    let fx = Fx::new().await;
    fx.engine.resident.store(900 * MB, Ordering::SeqCst);
    fx.remember(KOREAN_SET[0]).await;
    eventually("the worker is sampled", || {
        fx.service.status().resident_bytes == Some(900 * MB)
    })
    .await;
    assert_eq!(fx.governor.measured_total(), Some(900 * MB));
    // The chat model's footprint grows until both together pass the budget.
    let budget = fx.governor.budget_bytes();
    fx.knobs
        .chat_measured
        .store(budget - 500 * MB, Ordering::SeqCst);
    eventually("the worker is evicted", || {
        fx.service.status().state == EmbeddingWorkerState::Evicted
    })
    .await;
    assert_eq!(fx.engine.live_workers(), 0);
    assert!(fx.governor.measured_total().unwrap() <= budget);
    assert_eq!(fx.governor.evictable_bytes(), 0);
    fx.assert_within_budget();
}

#[tokio::test]
async fn critical_pressure_unloads_the_idle_worker() {
    let fx = Fx::new().await;
    fx.remember(KOREAN_SET[0]).await;
    assert_eq!(fx.engine.live_workers(), 1);
    *fx.knobs.pressure.lock().unwrap() = PressureLevel::Critical;
    eventually("unloaded under pressure", || fx.engine.live_workers() == 0).await;
    assert_eq!(fx.service.status().state, EmbeddingWorkerState::Idle);
    assert_eq!(fx.governor.reserved_bytes(), 0);
}

#[tokio::test]
async fn switching_the_setting_off_unloads_the_worker() {
    let fx = Fx::new().await;
    fx.remember(KOREAN_SET[0]).await;
    fx.knobs.enabled.store(false, Ordering::SeqCst);
    fx.service.settings_changed().await;
    assert_eq!(fx.engine.live_workers(), 0);
    assert_eq!(fx.governor.reserved_bytes(), 0);
}

// --------------------------------------------------------------------------- reindexing

async fn seed_without_vectors(fx: &Fx, n: usize) {
    fx.knobs.enabled.store(false, Ordering::SeqCst);
    for i in 0..n {
        fx.remember(&format!("{} (메모 {i})", KOREAN_SET[i % KOREAN_SET.len()]))
            .await;
    }
    fx.knobs.enabled.store(true, Ordering::SeqCst);
}

#[tokio::test]
async fn a_reindex_embeds_every_missing_memory_and_is_idempotent() {
    let fx = Fx::new().await;
    seed_without_vectors(&fx, 23).await;
    assert_eq!(fx.coverage().await, (23, 0, 23));
    let job = fx.reindexer.start(false).await.unwrap();
    assert_eq!(job.total, 23);
    fx.reindexer.wait_idle().await;
    let done = fx.reindexer.current().await.unwrap().unwrap();
    assert_eq!(done.status, ReindexJobStatus::Completed);
    assert_eq!((done.done, done.failed), (23, 0));
    assert!(done.finished_at.is_some());
    assert_eq!(fx.coverage().await, (23, 23, 0));
    let texts = fx.engine.texts.load(Ordering::SeqCst);
    assert_eq!(texts, 23);

    // Nothing to do the second time.
    let again = fx.reindexer.start(false).await.unwrap();
    assert_eq!(again.total, 0);
    fx.reindexer.wait_idle().await;
    assert_eq!(fx.engine.texts.load(Ordering::SeqCst), texts);
    // `force` re-embeds everything.
    let forced = fx.reindexer.start(true).await.unwrap();
    assert_eq!(forced.total, 23);
    fx.reindexer.wait_idle().await;
    assert_eq!(fx.engine.texts.load(Ordering::SeqCst), texts + 23);
}

#[tokio::test]
async fn an_edited_memory_is_stale_until_re_embedded() {
    let fx = Fx::new().await;
    let m = fx.remember(KOREAN_SET[3]).await;
    assert_eq!(fx.coverage().await, (1, 1, 0));
    // Change the content behind the manager's back (as an import or an old core would).
    let id_uid = m.uid.to_string();
    fx.db
        .run(move |conn| {
            conn.execute(
                "UPDATE memories SET content = '사용자는 녹차를 마신다' WHERE uid = ?",
                [id_uid],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(fx.coverage().await, (1, 0, 1));
    fx.reindexer.start(false).await.unwrap();
    fx.reindexer.wait_idle().await;
    assert_eq!(fx.coverage().await, (1, 1, 0));
}

#[tokio::test]
async fn a_reindex_resumes_after_a_core_restart() {
    let fx = Fx::new().await;
    seed_without_vectors(&fx, 40).await;
    fx.engine.embed_delay_ms.store(30, Ordering::SeqCst);
    fx.reindexer.start(false).await.unwrap();
    eventually("some batches done", || {
        fx.engine.texts.load(Ordering::SeqCst) >= 10
    })
    .await;
    let fx = fx.restart().await; // the job is persisted as running, mid-way
    let (job, cursor) = fx.store.latest_job().await.unwrap().unwrap();
    assert_eq!(job.status, ReindexJobStatus::Running);
    assert!(
        cursor > 0 && job.done >= 10 && job.done < 40,
        "{job:?} cursor {cursor}"
    );
    let before = fx.engine.texts.load(Ordering::SeqCst);
    fx.engine.embed_delay_ms.store(0, Ordering::SeqCst);

    let resumed = fx.reindexer.resume().await.unwrap().unwrap();
    assert_eq!(resumed.id, job.id);
    fx.reindexer.wait_idle().await;
    let finished = fx.reindexer.current().await.unwrap().unwrap();
    assert_eq!(finished.status, ReindexJobStatus::Completed);
    assert_eq!(finished.done, 40);
    assert_eq!(fx.coverage().await, (40, 40, 0));
    // Only the rest was embedded after the restart (at most one batch is redone).
    let after = fx.engine.texts.load(Ordering::SeqCst) - before;
    assert!(after <= 40 - job.done as usize + 5, "re-embedded {after}");
    // Nothing left to resume.
    assert!(fx.reindexer.resume().await.unwrap().is_none());
}

#[tokio::test]
async fn a_reindex_can_be_cancelled_and_restarted() {
    let fx = Fx::new().await;
    seed_without_vectors(&fx, 30).await;
    fx.engine.embed_delay_ms.store(40, Ordering::SeqCst);
    fx.reindexer.start(false).await.unwrap();
    eventually("started", || fx.engine.texts.load(Ordering::SeqCst) >= 5).await;
    let cancelled = fx.reindexer.cancel().await.unwrap().unwrap();
    assert_eq!(cancelled.status, ReindexJobStatus::Cancelled);
    assert!(!fx.reindexer.running());
    let (stored, _) = fx.store.latest_job().await.unwrap().unwrap();
    assert_eq!(stored.status, ReindexJobStatus::Cancelled);
    let (_, indexed, stale) = fx.coverage().await;
    assert!(indexed >= 5 && stale > 0);
    // A cancelled job is never resumed; a new one finishes the rest.
    assert!(fx.reindexer.resume().await.unwrap().is_none());
    fx.engine.embed_delay_ms.store(0, Ordering::SeqCst);
    let next = fx.reindexer.start(false).await.unwrap();
    assert_eq!(next.total, stale);
    fx.reindexer.wait_idle().await;
    assert_eq!(fx.coverage().await, (30, 30, 0));
}

#[tokio::test]
async fn a_reindex_waits_for_generation_and_pressure() {
    let fx = Fx::new().await;
    seed_without_vectors(&fx, 6).await;
    fx.knobs.generating.store(true, Ordering::SeqCst);
    fx.reindexer.start(false).await.unwrap();
    eventually("paused for the generation", || {
        fx.reindexer_paused_reason()
            .is_some_and(|r| r.contains("generation"))
    })
    .await;
    assert_eq!(fx.engine.texts.load(Ordering::SeqCst), 0);
    fx.knobs.generating.store(false, Ordering::SeqCst);
    *fx.knobs.pressure.lock().unwrap() = PressureLevel::Constrained;
    eventually("paused for pressure", || {
        fx.reindexer_paused_reason()
            .is_some_and(|r| r.contains("constrained"))
    })
    .await;
    assert_eq!(fx.engine.texts.load(Ordering::SeqCst), 0);
    *fx.knobs.pressure.lock().unwrap() = PressureLevel::Reduced;
    fx.reindexer.wait_idle().await;
    assert_eq!(fx.coverage().await, (6, 6, 0));
}

impl Fx {
    fn reindexer_paused_reason(&self) -> Option<String> {
        let job = futures::executor::block_on(self.reindexer.current()).ok()??;
        (job.status == ReindexJobStatus::Paused)
            .then_some(job.pause_reason)
            .flatten()
    }
}

#[tokio::test]
async fn a_failing_engine_fails_the_job_without_losing_memories() {
    let fx = Fx::new().await;
    seed_without_vectors(&fx, 4).await;
    fx.engine.fail_embed.store(true, Ordering::SeqCst);
    fx.reindexer.start(false).await.unwrap();
    fx.reindexer.wait_idle().await;
    let job = fx.reindexer.current().await.unwrap().unwrap();
    assert_eq!(job.status, ReindexJobStatus::Failed);
    assert!(job.error.is_some());
    assert_eq!(fx.coverage().await, (4, 0, 4));
}

#[tokio::test]
async fn a_model_change_re_embeds_with_the_new_dimension() {
    let fx = Fx::new().await;
    for text in &KOREAN_SET[..4] {
        fx.remember(text).await;
    }
    assert!(fx
        .vector_rows()
        .await
        .iter()
        .all(|(_, m, d)| m == "qwen3-embedding-0.6b-q8_0" && *d == 32));
    *fx.knobs.model_id.lock().unwrap() = "bge-m3".into();
    fx.refresh();
    fx.service.settings_changed().await; // unloads the old worker
    assert_eq!(fx.engine.live_workers(), 0);
    assert_eq!(
        fx.coverage().await,
        (4, 0, 4),
        "nothing is indexed for the new model"
    );
    // Search keeps working (FTS5 + the new model's vectors, of which there are none yet).
    assert!(!fx.search("서핑", 3).await.is_empty());
    let job = fx.reindexer.start(false).await.unwrap();
    assert_eq!((job.model_id.as_str(), job.total), ("bge-m3-q8_0-dim64", 4));
    fx.reindexer.wait_idle().await;
    let rows = fx.vector_rows().await;
    assert_eq!(rows.len(), 4, "the old model's vectors were purged");
    assert!(rows
        .iter()
        .all(|(_, m, d)| m == "bge-m3-q8_0-dim64" && *d == 64));
    let hits = fx.search("해변 파도타기", 3).await;
    assert_eq!(hits[0].memory.content, KOREAN_SET[0]);
    let specs = fx.engine.load_specs.lock().unwrap();
    assert!(specs
        .last()
        .unwrap()
        .path
        .ends_with("bge-m3-q8_0-dim64.gguf"));
}

#[tokio::test]
async fn deleting_a_memory_deletes_its_vector() {
    let fx = Fx::new().await;
    let a = fx.remember(KOREAN_SET[0]).await;
    fx.remember(KOREAN_SET[1]).await;
    assert_eq!(fx.vector_rows().await.len(), 2);
    fx.manager
        .erase(
            ErasureTarget::Memory,
            Some(a.uid.to_string()),
            &fx.user,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(fx.vector_rows().await.len(), 1);
    assert_eq!(fx.coverage().await, (1, 1, 0));
    let hits = fx.search("해변 파도타기", 3).await;
    assert!(hits.iter().all(|h| h.memory.uid != a.uid));
}

#[tokio::test]
async fn the_budget_and_cap_hold_through_a_load_evict_reload_cycle() {
    // Zero-OOM accounting: after every step the reserved total stays within min(setting, 15 GB).
    let fx = Fx::new().await;
    seed_without_vectors(&fx, 12).await;
    fx.engine.embed_delay_ms.store(15, Ordering::SeqCst);
    fx.reindexer.start(false).await.unwrap();
    let budget = fx.governor.budget_bytes();
    let mut chat_leases = Vec::new();
    for round in 0..6 {
        tokio::time::sleep(Duration::from_millis(25)).await;
        fx.assert_within_budget();
        if round % 2 == 0 {
            chat_leases = fx
                .governor
                .reserve(vec![ResourceReservationRequest {
                    owner: "model:chat".into(),
                    kind: ResourceKind::ModelWeights,
                    memory_bytes: budget - 200 * MB,
                }])
                .await
                .unwrap();
            fx.assert_within_budget();
            assert_eq!(fx.engine.live_workers(), 0);
        } else {
            fx.governor
                .release(&chat_leases.iter().map(|l| l.id).collect::<Vec<_>>())
                .await;
        }
    }
    fx.engine.embed_delay_ms.store(0, Ordering::SeqCst);
    fx.reindexer.wait_idle().await;
    fx.assert_within_budget();
    assert_eq!(fx.coverage().await, (12, 12, 0));
    assert!(fx.service.evictions() >= 1);
    assert!(budget <= 15 * GB);
}

// --------------------------------------------------------------------------- vector-path filters

async fn remember_with(
    fx: &Fx,
    content: &str,
    edit: impl FnOnce(&mut MemoryProposal),
) -> MemoryRecord {
    let mut proposal = MemoryProposal::new(MemoryKind::Semantic, "user", content);
    edit(&mut proposal);
    fx.manager
        .remember(proposal, fx.user.clone(), "remember")
        .await
        .unwrap()
        .memory
        .unwrap()
}

fn agent_in(session: Uuid) -> Principal {
    Principal {
        kind: PrincipalKind::Agent,
        name: "agent".into(),
        session_id: Some(session),
        task_id: None,
    }
}

async fn vector_search(
    fx: &Fx,
    text: &str,
    principal: &Principal,
    tags: Option<Vec<String>>,
) -> Vec<MemoryHit> {
    fx.manager
        .search(
            MemoryQuery {
                text: text.into(),
                limit: 5,
                tags,
                ..MemoryQuery::default()
            },
            principal,
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn the_vector_path_keeps_working_memory_inside_its_session() {
    let fx = Fx::new().await;
    let (mine, other) = (Uuid::new_v4(), Uuid::new_v4());
    let working = remember_with(&fx, KOREAN_SET[2], |p| {
        p.kind = MemoryKind::Working;
        p.session_id = Some(mine);
    })
    .await;
    // "멍멍이는 뭐라고 불러?" shares no word with the memory: only the vector path finds it.
    let seen = vector_search(&fx, "멍멍이는 뭐라고 불러?", &agent_in(mine), None).await;
    assert!(
        seen.iter().any(|h| h.memory.uid == working.uid),
        "own session sees it"
    );
    let leaked = vector_search(&fx, "멍멍이는 뭐라고 불러?", &agent_in(other), None).await;
    assert!(
        leaked.iter().all(|h| h.memory.uid != working.uid),
        "another session must not see working memory: {leaked:?}"
    );
}

#[tokio::test]
async fn the_vector_path_drops_expired_memories_and_honours_tags() {
    let fx = Fx::new().await;
    let expired = remember_with(&fx, KOREAN_SET[2], |p| {
        p.valid_until = Some(Timestamp::now().plus_seconds(-3600.0));
    })
    .await;
    let tagged = remember_with(&fx, KOREAN_SET[1], |p| p.tags = vec!["food".into()]).await;
    let hits = fx.search("멍멍이는 뭐라고 불러?", 5).await;
    assert!(
        hits.iter().all(|h| h.memory.uid != expired.uid),
        "expired memory returned: {hits:?}"
    );

    let user = fx.user.clone();
    let other_tag =
        vector_search(&fx, "얼큰한 요리 괜찮아?", &user, Some(vec!["pets".into()])).await;
    assert!(
        other_tag.iter().all(|h| h.memory.uid != tagged.uid),
        "tag filter ignored: {other_tag:?}"
    );
    let same_tag =
        vector_search(&fx, "얼큰한 요리 괜찮아?", &user, Some(vec!["food".into()])).await;
    assert_eq!(same_tag.first().map(|h| h.memory.uid), Some(tagged.uid));
}

#[tokio::test]
async fn filtered_out_vectors_do_not_crowd_out_allowed_ones() {
    let fx = Fx::new().await;
    let other = Uuid::new_v4();
    // Many near-identical working memories of another session rank above the allowed one.
    for i in 0..30 {
        remember_with(&fx, &format!("{} {i}번", KOREAN_SET[2]), |p| {
            p.kind = MemoryKind::Working;
            p.session_id = Some(other);
        })
        .await;
    }
    let allowed = remember_with(&fx, "사용자의 반려견은 갈색이다", |_| {}).await;
    let hits = vector_search(
        &fx,
        "멍멍이는 뭐라고 불러?",
        &agent_in(Uuid::new_v4()),
        None,
    )
    .await;
    assert!(hits.iter().all(|h| h.memory.kind != MemoryKind::Working));
    assert!(hits.iter().any(|h| h.memory.uid == allowed.uid), "{hits:?}");
}

#[tokio::test]
async fn a_chat_reservation_racing_the_worker_start_keeps_the_budget() {
    use futures::FutureExt;
    let fx = Fx::new().await;
    let budget = fx.governor.budget_bytes();
    let governor = fx.governor.clone();
    let chat: Arc<Mutex<Vec<uuid::Uuid>>> = Arc::default();
    let held = chat.clone();
    // The chat model reserves right after the worker's reservation, before the worker exists.
    *fx.engine.on_create.lock().unwrap() = Some(Box::new(move || {
        let leases = governor
            .reserve(vec![ResourceReservationRequest {
                owner: "model:qwen3.5-9b".into(),
                kind: ResourceKind::ModelWeights,
                memory_bytes: budget - 100 * MB,
            }])
            .now_or_never()
            .expect("reserve never waits")
            .unwrap();
        *held.lock().unwrap() = leases.iter().map(|l| l.id).collect();
    }));
    fx.remember(KOREAN_SET[0]).await; // the memory is saved; its vector waits
    assert_eq!(
        chat.lock().unwrap().len(),
        1,
        "the chat model got its memory"
    );
    assert_eq!(
        fx.engine.live_workers(),
        0,
        "no worker runs without a lease"
    );
    assert_eq!(
        fx.engine.loads.load(Ordering::SeqCst),
        0,
        "the load never started"
    );
    assert_eq!(fx.governor.evictable_bytes(), 0);
    assert_eq!(fx.governor.reserved_bytes(), budget - 100 * MB);
    fx.assert_within_budget();
    let status = fx.service.status();
    assert_eq!(status.state, EmbeddingWorkerState::Evicted);
    assert_eq!(status.evictions, 1);

    // Once the chat model is gone the worker loads normally again.
    let ids = chat.lock().unwrap().clone();
    fx.governor.release(&ids).await;
    fx.remember(KOREAN_SET[1]).await;
    assert_eq!(fx.service.status().state, EmbeddingWorkerState::Ready);
    fx.assert_within_budget();
}

// --------------------------------------------------------------------------- concurrent transitions

/// Wraps the real store and pauses on job reads/saves, so that two callers entering `start`,
/// `resume` or `catch_up` at the same time would both pass the "nothing is running" check if
/// those transitions were not serialized.
struct SlowJobStore {
    inner: Arc<SqliteMemoryStore>,
    delay: Duration,
    saved: Mutex<Vec<(Uuid, ReindexJobStatus)>>,
}

#[async_trait]
impl EmbeddingIndexStore for SlowJobStore {
    async fn coverage(&self, model: &str, dim: i64) -> LaiResult<EmbeddingCoverage> {
        self.inner.coverage(model, dim).await
    }
    async fn pending(
        &self,
        model: &str,
        dim: i64,
        after_id: i64,
        limit: i64,
        force: bool,
    ) -> LaiResult<(Vec<EmbeddingWork>, Option<i64>)> {
        self.inner.pending(model, dim, after_id, limit, force).await
    }
    async fn put_vector(
        &self,
        memory_id: i64,
        model: &str,
        dim: i64,
        vector: Vec<u8>,
        content_sha256: &str,
    ) -> LaiResult<bool> {
        self.inner
            .put_vector(memory_id, model, dim, vector, content_sha256)
            .await
    }
    async fn purge_other_models(&self, keep_model: &str) -> LaiResult<i64> {
        self.inner.purge_other_models(keep_model).await
    }
    async fn save_job(&self, job: &EmbeddingReindexJob, cursor: i64) -> LaiResult<()> {
        tokio::time::sleep(self.delay).await;
        self.saved.lock().unwrap().push((job.id, job.status));
        self.inner.save_job(job, cursor).await
    }
    async fn latest_job(&self) -> LaiResult<Option<(EmbeddingReindexJob, i64)>> {
        tokio::time::sleep(self.delay).await;
        self.inner.latest_job().await
    }
}

impl Fx {
    /// A reindexer over a store that pauses on every job read/save (to widen the start window).
    fn slow_reindexer(&self) -> (Arc<EmbeddingReindexer>, Arc<SlowJobStore>) {
        let store = Arc::new(SlowJobStore {
            inner: self.store.clone(),
            delay: Duration::from_millis(25),
            saved: Mutex::new(Vec::new()),
        });
        let (k5, k6) = (self.knobs.clone(), self.knobs.clone());
        let reindexer = EmbeddingReindexer::new(
            self.service.clone(),
            store.clone(),
            Arc::new(move || k5.generating.load(Ordering::SeqCst)),
            Arc::new(move || *k6.pressure.lock().unwrap()),
            ReindexConfig {
                batch_size: 5,
                pause_poll: Duration::from_millis(20),
                max_failed_batches: 2,
            },
        );
        (reindexer, store)
    }
}

#[tokio::test]
async fn concurrent_starts_share_one_job_and_never_clobber_the_run_slot() {
    let fx = Fx::new().await;
    seed_without_vectors(&fx, 12).await;
    fx.engine.embed_delay_ms.store(15, Ordering::SeqCst);
    let (rx, slow) = fx.slow_reindexer();

    let (a, b, c, d) = tokio::join!(
        rx.start(false),
        rx.start(true),
        rx.catch_up(),
        rx.start(false),
    );
    let a = a.unwrap();
    assert_eq!(
        b.unwrap().id,
        a.id,
        "a concurrent start replaced the running job"
    );
    assert_eq!(
        c.unwrap().map(|job| job.id),
        Some(a.id),
        "catch_up spawned a second job"
    );
    assert_eq!(d.unwrap().id, a.id);
    assert_eq!(rx.running_job_id(), Some(a.id));
    rx.wait_idle().await;
    assert!(!rx.running());
    let done = rx.current().await.unwrap().unwrap();
    assert_eq!((done.id, done.status), (a.id, ReindexJobStatus::Completed));
    assert_eq!(fx.coverage().await, (12, 12, 0));

    // Only one job was ever created: every persisted save belongs to the job we were handed.
    let ids: std::collections::HashSet<Uuid> = slow
        .saved
        .lock()
        .unwrap()
        .iter()
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(ids, std::collections::HashSet::from([a.id]));
}

#[tokio::test]
async fn concurrent_catch_up_and_start_resume_the_paused_job_once() {
    let fx = Fx::new().await;
    seed_without_vectors(&fx, 12).await;
    // A job persisted as paused (a chat generation was running), as after a core restart.
    fx.knobs.generating.store(true, Ordering::SeqCst);
    let job = fx.reindexer.start(false).await.unwrap();
    eventually("paused for the generation", || {
        fx.reindexer_paused_reason()
            .is_some_and(|r| r.contains("generation"))
    })
    .await;
    let fx = fx.restart().await; // a new core over the same database
    fx.knobs.generating.store(false, Ordering::SeqCst);
    fx.engine.embed_delay_ms.store(10, Ordering::SeqCst);

    let (rx, slow) = fx.slow_reindexer();
    let (a, b, c) = tokio::join!(rx.catch_up(), rx.catch_up(), rx.start(false));
    let a = a.unwrap().unwrap();
    assert_eq!(a.id, job.id, "the persisted job was resumed, not replaced");
    assert_eq!(b.unwrap().map(|j| j.id), Some(job.id));
    assert_eq!(c.unwrap().id, job.id);
    assert_eq!(rx.running_job_id(), Some(job.id));
    rx.wait_idle().await;
    let finished = rx.current().await.unwrap().unwrap();
    assert_eq!(
        (finished.id, finished.status),
        (job.id, ReindexJobStatus::Completed)
    );
    assert_eq!(fx.coverage().await, (12, 12, 0));
    let ids: std::collections::HashSet<Uuid> = slow
        .saved
        .lock()
        .unwrap()
        .iter()
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(ids, std::collections::HashSet::from([job.id]));
}
