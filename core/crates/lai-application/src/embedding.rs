//! Phase 8.5: the embedding worker — a local GGUF sentence-embedding model (Qwen3-Embedding,
//! bge-m3, ...) in its own llama.cpp engine process, used by the memory manager as its
//! [`EmbeddingProvider`].
//!
//! Memory: the worker's memory is an *evictable* lease inside the model budget (≤ 15 GB). It is
//! reserved only when the worker loads, and the chat/generation model always wins:
//!
//! * the worker's own reservation never evicts anything; if the budget is taken it is denied
//!   (`MEMORY_CAP_EXCEEDED`), the memory still saves, and the reindex job retries later;
//! * a chat model reservation that does not fit evicts it: the governor kills the worker and drops
//!   its lease before the chat model's lease is granted;
//! * its measured footprint counts towards the budget, and if everything measured together
//!   exceeds the budget the worker is the one killed;
//! * it unloads itself after `idle_unload` without requests, and when the system is CRITICAL.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use uuid::Uuid;

use lai_contracts::components::embeddings::{
    EmbeddingModelInfo, EmbeddingWorkerState, EmbeddingWorkerStatus,
};
use lai_contracts::components::governor::PressureLevel;
use lai_contracts::components::memory::EmbeddingProvider;
use lai_contracts::components::model_runtime::{
    EngineHost, EngineHostFactory, EngineLoadSpec, ModelEngine, ModelFormat,
};
use lai_contracts::components::resources::{ResourceKind, ResourceReservationRequest};
use lai_contracts::errors::{ErrorKind, LaiError, LaiResult};

use crate::memory::ModelMemoryGovernor;

/// Lists the embedding models on disk (infrastructure: `lai_infra_models::scan_embedding_models`).
pub type EmbeddingModelLister = Arc<dyn Fn() -> Vec<EmbeddingModelInfo> + Send + Sync>;
/// Resolves a model id against the listed models.
pub type EmbeddingModelResolver =
    Arc<dyn Fn(&[EmbeddingModelInfo], &str) -> Option<EmbeddingModelInfo> + Send + Sync>;
pub type FlagSource = Arc<dyn Fn() -> bool + Send + Sync>;
pub type TextSource = Arc<dyn Fn() -> String + Send + Sync>;
pub type PressureSource = Arc<dyn Fn() -> PressureLevel + Send + Sync>;

/// Owner prefix of the worker's leases in the resource snapshot.
pub const EMBEDDING_LEASE_OWNER: &str = "embedding";

/// Qwen3-Embedding is instruction-tuned: queries carry a task, documents do not.
const QWEN3_QUERY_INSTRUCTION: &str =
    "Instruct: Given a search query, retrieve the stored memories that answer it\nQuery:";

/// Architectures without a KV cache (bidirectional encoders).
const ENCODERS: [&str; 5] = [
    "bert",
    "nomic-bert",
    "jina-bert-v2",
    "xlm-roberta",
    "t5encoder",
];

#[derive(Clone, Debug)]
pub struct EmbeddingConfig {
    /// Context of the embedding worker (texts are truncated to it).
    pub context_length: i64,
    /// Engine runtime overhead added to the lease (Python, llama.cpp, Metal).
    pub overhead_bytes: i64,
    /// Texts per `embed` command.
    pub batch_size: usize,
    /// Unload after this long without a request.
    pub idle_unload: Duration,
    /// Footprint sampling interval.
    pub sample_interval: Duration,
    pub load_timeout_seconds: f64,
}

impl Default for EmbeddingConfig {
    fn default() -> Self {
        Self {
            context_length: 2048,
            overhead_bytes: 384 * 1024 * 1024,
            batch_size: 16,
            idle_unload: Duration::from_secs(15),
            sample_interval: Duration::from_millis(500),
            load_timeout_seconds: 120.0,
        }
    }
}

/// The lease the worker reserves for `model` at `context_length`: weights + KV cache (decoders)
/// + one full-context activation batch + runtime overhead. Pessimistic, like the chat estimate.
pub fn embedding_lease_bytes(
    model: &EmbeddingModelInfo,
    context_length: i64,
    overhead: i64,
) -> i64 {
    let ctx = context_length.min(model.context_length).max(1);
    let dims = model.dimensions.max(1);
    let kv = if ENCODERS.contains(&model.architecture.as_str()) {
        0
    } else {
        // ~ 2 (K,V) × layers × kv_dim × 2 bytes per token; ≈ 112 × hidden for Qwen3-class models.
        ctx * dims * 112
    };
    let activations = ctx * dims * 4 * 8;
    model.size_bytes + kv + activations + overhead
}

struct Worker {
    model: EmbeddingModelInfo,
    host: Arc<dyn EngineHost>,
    lease_ids: Vec<Uuid>,
    lease_bytes: i64,
    generation: u64,
}

struct Slot {
    state: EmbeddingWorkerState,
    worker: Option<Worker>,
    last_error: Option<String>,
    last_used: Instant,
    resident: Option<i64>,
    peak: Option<i64>,
}

pub struct EmbeddingService {
    me: Weak<EmbeddingService>,
    governor: Arc<ModelMemoryGovernor>,
    host_factory: Arc<dyn EngineHostFactory>,
    lister: EmbeddingModelLister,
    resolver: EmbeddingModelResolver,
    enabled: FlagSource,
    model_id: TextSource,
    pressure: PressureSource,
    config: EmbeddingConfig,
    slot: Mutex<Slot>,
    /// Serializes loads and unloads.
    lifecycle: tokio::sync::Mutex<()>,
    /// The worker runs one batch at a time.
    busy: tokio::sync::Mutex<()>,
    evictions: AtomicI64,
    generations: AtomicU64,
    /// Embedding requests served (texts), for status and tests.
    embedded_texts: AtomicI64,
    /// The directory listing, re-read at most every `MODEL_LIST_TTL` (every search asks).
    models_cache: Mutex<Option<(Instant, Vec<EmbeddingModelInfo>)>>,
}

const MODEL_LIST_TTL: Duration = Duration::from_secs(5);

impl EmbeddingService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        governor: Arc<ModelMemoryGovernor>,
        host_factory: Arc<dyn EngineHostFactory>,
        lister: EmbeddingModelLister,
        resolver: EmbeddingModelResolver,
        enabled: FlagSource,
        model_id: TextSource,
        pressure: PressureSource,
        config: EmbeddingConfig,
    ) -> Arc<Self> {
        let service = Arc::new_cyclic(|me: &Weak<EmbeddingService>| EmbeddingService {
            me: me.clone(),
            governor: governor.clone(),
            host_factory,
            lister,
            resolver,
            enabled,
            model_id,
            pressure,
            config,
            slot: Mutex::new(Slot {
                state: EmbeddingWorkerState::Idle,
                worker: None,
                last_error: None,
                last_used: Instant::now(),
                resident: None,
                peak: None,
            }),
            lifecycle: tokio::sync::Mutex::new(()),
            busy: tokio::sync::Mutex::new(()),
            evictions: AtomicI64::new(0),
            generations: AtomicU64::new(0),
            embedded_texts: AtomicI64::new(0),
            models_cache: Mutex::new(None),
        });
        let weak = Arc::downgrade(&service);
        governor.add_measured_source(Arc::new(move || {
            weak.upgrade().and_then(|svc| svc.measure_now())
        }));
        service
    }

    fn slot(&self) -> MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn enabled(&self) -> bool {
        (self.enabled)()
    }

    pub fn model_id_setting(&self) -> String {
        (self.model_id)()
    }

    pub fn available_models(&self) -> Vec<EmbeddingModelInfo> {
        let mut cache = self.models_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, models)) = cache.as_ref() {
            if at.elapsed() < MODEL_LIST_TTL {
                return models.clone();
            }
        }
        let models = (self.lister)();
        *cache = Some((Instant::now(), models.clone()));
        models
    }

    /// Forget the cached directory listing (a model was added or removed).
    pub fn refresh_models(&self) {
        *self.models_cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// The model `memory.embedding_model_id` resolves to.
    pub fn resolved_model(&self) -> Option<EmbeddingModelInfo> {
        let models = self.available_models();
        (self.resolver)(&models, &self.model_id_setting())
    }

    pub fn evictions(&self) -> i64 {
        self.evictions.load(Ordering::SeqCst)
    }

    pub fn embedded_texts(&self) -> i64 {
        self.embedded_texts.load(Ordering::SeqCst)
    }

    /// Peak measured footprint of the current or last worker.
    pub fn peak_resident_bytes(&self) -> Option<i64> {
        self.slot().peak
    }

    /// Measured footprint of the running worker.
    pub fn measure_now(&self) -> Option<i64> {
        let host = self.slot().worker.as_ref().map(|w| w.host.clone())?;
        host.resident_bytes()
    }

    pub fn status(&self) -> EmbeddingWorkerStatus {
        let resolved = self.resolved_model();
        let slot = self.slot();
        let state = if !self.enabled() {
            EmbeddingWorkerState::Disabled
        } else if resolved.is_none() && slot.worker.is_none() {
            EmbeddingWorkerState::Unavailable
        } else {
            slot.state
        };
        EmbeddingWorkerStatus {
            state,
            model_id: slot
                .worker
                .as_ref()
                .map(|w| w.model.id.clone())
                .or_else(|| resolved.map(|m| m.id)),
            pid: slot.worker.as_ref().and_then(|w| w.host.pid()),
            resident_bytes: slot.resident,
            lease_bytes: slot.worker.as_ref().map_or(0, |w| w.lease_bytes),
            evictions: self.evictions(),
            last_error: slot.last_error.clone(),
        }
    }

    // ------------------------------------------------------------------ lifecycle

    /// The loaded worker's host, loading the configured model first if needed.
    async fn ensure_loaded(&self) -> LaiResult<(Arc<dyn EngineHost>, EmbeddingModelInfo)> {
        if !self.enabled() {
            return Err(LaiError::conflict("embeddings are switched off")
                .detail("setting", "memory.embeddings_enabled"));
        }
        let Some(model) = self.resolved_model() else {
            return Err(
                LaiError::not_found("no embedding model matches the setting")
                    .detail("model_id", self.model_id_setting()),
            );
        };
        let _lifecycle = self.lifecycle.lock().await;
        let stale = {
            let slot = self.slot();
            match &slot.worker {
                Some(w) if w.model.id == model.id && w.host.alive() => {
                    return Ok((w.host.clone(), w.model.clone()));
                }
                Some(_) => true,
                None => false,
            }
        };
        if stale {
            self.unload_locked("model changed").await;
        }
        self.load_locked(model).await
    }

    async fn load_locked(
        &self,
        model: EmbeddingModelInfo,
    ) -> LaiResult<(Arc<dyn EngineHost>, EmbeddingModelInfo)> {
        let context_length = self.config.context_length.min(model.context_length).max(64);
        let bytes = embedding_lease_bytes(&model, context_length, self.config.overhead_bytes);
        let generation = self.generations.fetch_add(1, Ordering::SeqCst) + 1;
        let owner = format!("{EMBEDDING_LEASE_OWNER}:{}", model.id);
        let me = self.me.clone();
        // Set when the governor takes the lease back. The chat model may reserve right after our
        // reservation and before the worker is in the slot, where `evicted` finds nothing to kill;
        // this flag makes the load stop then instead of running without a lease.
        let lease_lost = Arc::new(AtomicBool::new(false));
        let lost = lease_lost.clone();
        let evict = Arc::new(move |_owner: &str| {
            lost.store(true, Ordering::SeqCst);
            if let Some(svc) = me.upgrade() {
                svc.evicted(generation, "evicted: the chat model needs the memory");
            }
        });
        let leases = match self
            .governor
            .reserve_evictable(
                vec![ResourceReservationRequest {
                    owner,
                    kind: ResourceKind::ModelWeights,
                    memory_bytes: bytes,
                }],
                evict,
            )
            .await
        {
            Ok(leases) => leases,
            Err(err) => {
                log::warn!(
                    "embedding.load_denied model={} lease_bytes={bytes} reserved={} budget={}",
                    model.id,
                    self.governor.reserved_bytes(),
                    self.governor.budget_bytes()
                );
                let mut slot = self.slot();
                slot.last_error = Some("the model memory budget is taken by the chat model".into());
                return Err(err.detail("yields_to", "chat model"));
            }
        };
        let lease_ids: Vec<Uuid> = leases.iter().map(|l| l.id).collect();
        let host = self.host_factory.create();
        {
            let me = self.me.clone();
            host.set_exit_handler(Box::new(move |exit| {
                if exit.expected {
                    return;
                }
                if let Some(svc) = me.upgrade() {
                    svc.crashed(generation, &exit.detail);
                }
            }));
        }
        {
            let mut slot = self.slot();
            slot.state = EmbeddingWorkerState::Loading;
            slot.worker = Some(Worker {
                model: model.clone(),
                host: host.clone(),
                lease_ids: lease_ids.clone(),
                lease_bytes: bytes,
                generation,
            });
            slot.resident = None;
            slot.peak = None;
        }
        if lease_lost.load(Ordering::SeqCst) {
            return Err(self.lost_before_load(generation));
        }
        let spec = EngineLoadSpec {
            engine: ModelEngine::LlamaCpp,
            format: ModelFormat::Gguf,
            path: model.path.clone(),
            context_length,
            memory_limit_bytes: bytes,
            embedding: true,
            options: Default::default(),
        };
        let loaded = host.load(spec).await;
        let result = match loaded {
            Ok(info) if info.dimensions.is_some_and(|d| d != model.dimensions) => Err(
                LaiError::model_load("the embedding model reports another dimension")
                    .detail("expected", model.dimensions)
                    .detail("reported", info.dimensions),
            ),
            Ok(info) => Ok(info),
            Err(err) => Err(err),
        };
        match result {
            Ok(info) => {
                let still_mine = {
                    let mut slot = self.slot();
                    let mine = !lease_lost.load(Ordering::SeqCst)
                        && slot
                            .worker
                            .as_ref()
                            .is_some_and(|w| w.generation == generation);
                    if mine {
                        slot.state = EmbeddingWorkerState::Ready;
                        slot.last_error = None;
                        slot.last_used = Instant::now();
                    }
                    mine
                };
                if !still_mine {
                    // Evicted while loading (the governor has already dropped the lease).
                    {
                        let mut slot = self.slot();
                        if slot
                            .worker
                            .as_ref()
                            .is_some_and(|w| w.generation == generation)
                        {
                            slot.worker = None;
                            slot.state = EmbeddingWorkerState::Evicted;
                        }
                    }
                    host.kill("evicted while loading");
                    return Err(LaiError::resource_exhausted(
                        "the embedding worker was evicted for the chat model",
                    ));
                }
                log::info!(
                    "embedding.loaded model={} pid={} load_s={:.2} lease_bytes={bytes} pooling={:?}",
                    model.id,
                    info.pid,
                    info.load_seconds,
                    info.pooling
                );
                self.spawn_monitor(generation);
                Ok((host, model))
            }
            Err(err) => {
                host.kill("load failed");
                self.governor.release_now(&lease_ids);
                let mut slot = self.slot();
                if slot
                    .worker
                    .as_ref()
                    .is_some_and(|w| w.generation == generation)
                {
                    slot.worker = None;
                    slot.state = EmbeddingWorkerState::Failed;
                }
                slot.last_error = Some(err.message.clone());
                Err(err)
            }
        }
    }

    /// The lease went back to the governor before the worker was started: forget the worker.
    fn lost_before_load(&self, generation: u64) -> LaiError {
        let mut slot = self.slot();
        // Still in the slot: `evicted` ran before it was there and counted nothing.
        if slot
            .worker
            .as_ref()
            .is_some_and(|w| w.generation == generation)
        {
            slot.worker = None;
            slot.state = EmbeddingWorkerState::Evicted;
            slot.last_error = Some("evicted: the chat model needs the memory".into());
            self.evictions.fetch_add(1, Ordering::SeqCst);
        }
        LaiError::resource_exhausted("the embedding worker was evicted for the chat model")
    }

    /// Called by the governor (under its lock) when the chat model needs the memory: kill the
    /// worker now; the governor drops the lease.
    fn evicted(&self, generation: u64, reason: &str) {
        let host = {
            let mut slot = self.slot();
            if !slot
                .worker
                .as_ref()
                .is_some_and(|w| w.generation == generation)
            {
                return;
            }
            let worker = slot.worker.take();
            slot.state = EmbeddingWorkerState::Evicted;
            slot.last_error = Some(reason.to_string());
            slot.resident = None;
            worker.map(|w| w.host)
        };
        self.evictions.fetch_add(1, Ordering::SeqCst);
        if let Some(host) = host {
            log::warn!("embedding.evicted pid={:?} reason={reason}", host.pid());
            host.kill(reason);
        }
    }

    /// Evict the worker ourselves (cap breach, pressure): kill it and release its lease.
    fn evict_self(&self, generation: u64, reason: &str) {
        let lease_ids = {
            let slot = self.slot();
            match &slot.worker {
                Some(w) if w.generation == generation => w.lease_ids.clone(),
                _ => return,
            }
        };
        self.evicted(generation, reason);
        self.governor.release_now(&lease_ids);
    }

    fn crashed(&self, generation: u64, detail: &str) {
        let lease_ids = {
            let mut slot = self.slot();
            if !slot
                .worker
                .as_ref()
                .is_some_and(|w| w.generation == generation)
            {
                return;
            }
            let worker = slot.worker.take();
            slot.state = EmbeddingWorkerState::Failed;
            slot.last_error = Some(format!("the embedding worker exited: {detail}"));
            slot.resident = None;
            worker.map(|w| w.lease_ids).unwrap_or_default()
        };
        log::error!("embedding.crash detail={detail}");
        self.governor.release_now(&lease_ids);
    }

    async fn unload_locked(&self, reason: &str) {
        let worker = {
            let mut slot = self.slot();
            let worker = slot.worker.take();
            if worker.is_some() {
                slot.state = EmbeddingWorkerState::Idle;
                slot.resident = None;
            }
            worker
        };
        if let Some(worker) = worker {
            log::info!("embedding.unload model={} reason={reason}", worker.model.id);
            worker.host.shutdown(5.0).await;
            self.governor.release_now(&worker.lease_ids);
        }
    }

    /// Stop the worker (settings change, idle, shutdown). Waits for a running batch.
    pub async fn unload(&self, reason: &str) {
        let _lifecycle = self.lifecycle.lock().await;
        let _busy = self.busy.lock().await;
        self.unload_locked(reason).await;
    }

    /// React to `memory.embeddings_enabled` / `memory.embedding_model_id` changes.
    pub async fn settings_changed(&self) {
        let loaded = self.slot().worker.as_ref().map(|w| w.model.id.clone());
        let Some(loaded) = loaded else { return };
        let wanted = self.resolved_model().map(|m| m.id);
        if !self.enabled() || wanted.as_deref() != Some(loaded.as_str()) {
            self.unload("settings changed").await;
        }
    }

    fn spawn_monitor(&self, generation: u64) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let me = self.me.clone();
        let interval = self.config.sample_interval;
        handle.spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                let Some(svc) = me.upgrade() else { return };
                if !svc.monitor_tick(generation).await {
                    return;
                }
            }
        });
    }

    /// One footprint / idle / pressure check. False when the worker is gone.
    async fn monitor_tick(&self, generation: u64) -> bool {
        let host = {
            let slot = self.slot();
            match &slot.worker {
                Some(w) if w.generation == generation => w.host.clone(),
                _ => return false,
            }
        };
        if let Some(measured) = host.resident_bytes() {
            let mut slot = self.slot();
            slot.resident = Some(measured);
            slot.peak = Some(slot.peak.unwrap_or(0).max(measured));
        }
        // Everything measured (chat model + this worker) must stay within the budget; the
        // embedding worker is always the one that goes.
        let budget = self.governor.budget_bytes();
        if let Some(total) = self.governor.measured_total() {
            if total > budget {
                log::error!(
                    "embedding.memory_cap_evict measured_total={total} budget_bytes={budget}"
                );
                self.evict_self(generation, "evicted: measured memory exceeded the budget");
                return false;
            }
        }
        let idle = self.busy.try_lock().is_ok();
        let idle_for = self.slot().last_used.elapsed();
        if idle && (self.pressure)() >= PressureLevel::Critical {
            self.unload("system pressure critical").await;
            return false;
        }
        if idle && idle_for >= self.config.idle_unload {
            self.unload("idle").await;
            return false;
        }
        true
    }

    // ------------------------------------------------------------------ embedding

    async fn embed_batches(&self, texts: Vec<String>) -> LaiResult<Vec<Vec<f64>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let mut out = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(self.config.batch_size.max(1)) {
            let (host, model) = self.ensure_loaded().await?;
            let _busy = self.busy.lock().await;
            self.slot().last_used = Instant::now();
            let vectors = host.embed(chunk.to_vec()).await.map_err(|err| {
                if err.kind == ErrorKind::RequestCancelled || !host.alive() {
                    LaiError::resource_exhausted(
                        "the embedding worker stopped (evicted for the chat model or crashed)",
                    )
                    .detail("cause", err.message.clone())
                } else {
                    err
                }
            })?;
            if vectors.iter().any(|v| v.len() as i64 != model.dimensions) {
                return Err(LaiError::model(
                    "the embedding model returned another dimension",
                ));
            }
            self.slot().last_used = Instant::now();
            self.embedded_texts
                .fetch_add(chunk.len() as i64, Ordering::SeqCst);
            out.extend(vectors);
        }
        Ok(out)
    }
}

/// The query instruction for a model id (Qwen3-Embedding family), if any.
pub fn query_instruction(model_id: &str) -> Option<&'static str> {
    model_id
        .to_lowercase()
        .contains("qwen3-embedding")
        .then_some(QWEN3_QUERY_INSTRUCTION)
}

#[async_trait]
impl EmbeddingProvider for EmbeddingService {
    fn model_name(&self) -> String {
        self.resolved_model()
            .map(|m| m.id)
            .unwrap_or_else(|| self.model_id_setting().trim().to_lowercase())
    }

    fn dimensions(&self) -> usize {
        self.resolved_model()
            .map_or(0, |m| usize::try_from(m.dimensions).unwrap_or(0))
    }

    async fn embed(&self, texts: Vec<String>) -> LaiResult<Vec<Vec<f64>>> {
        self.embed_batches(texts).await
    }

    async fn embed_query(&self, text: String) -> LaiResult<Vec<f64>> {
        let text = match query_instruction(&self.model_name()) {
            Some(instruction) => format!("{instruction}{text}"),
            None => text,
        };
        let mut vectors = self.embed_batches(vec![text]).await?;
        vectors
            .pop()
            .ok_or_else(|| LaiError::internal("the embedder returned no vector"))
    }

    fn active(&self) -> bool {
        self.enabled() && self.resolved_model().is_some()
    }
}
