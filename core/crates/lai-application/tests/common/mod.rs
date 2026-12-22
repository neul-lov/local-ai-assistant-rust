//! In-memory fakes shared by the integration tests: audit log, settings store, a scripted engine
//! host (stands in for the MLX / llama.cpp worker processes), the model catalog and a memory probe.

#![allow(dead_code)]

pub mod db;
pub mod scripted_lm;

use std::collections::HashSet;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::{self, StreamExt};
use uuid::Uuid;

use lai_contracts::audit::{AuditEvent, AuditSink};
use lai_contracts::components::model_runtime::{
    ChatMessage, ChunkStream, EngineExit, EngineHost, EngineHostFactory, EngineInfo,
    EngineLoadSpec, ExitHandler, FinishReason, GenerationChunk, GenerationRequest, InferenceParams,
    ModelArchitecture, ModelCatalog, ModelDescriptor, ModelEngine, ModelFamily, ModelFormat,
    ModelSource,
};
use lai_contracts::components::resources::{SystemMemory, SystemMemoryProbe};
use lai_contracts::errors::{LaiError, LaiResult};
use lai_contracts::settings::setting_definitions;
use lai_contracts::storage::SettingsStore;
use lai_contracts::{JsonMap, JsonValue};

pub const GB: i64 = 1_000_000_000;

// --------------------------------------------------------------------------- audit

#[derive(Default)]
pub struct MemAudit {
    pub events: Mutex<Vec<AuditEvent>>,
}

impl MemAudit {
    pub fn types(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.event_type.clone())
            .collect()
    }

    pub fn of_type(&self, event_type: &str) -> Vec<AuditEvent> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.event_type == event_type)
            .cloned()
            .collect()
    }
}

#[async_trait]
impl AuditSink for MemAudit {
    async fn record(&self, event: AuditEvent) -> LaiResult<()> {
        self.events.lock().unwrap().push(event);
        Ok(())
    }
}

// --------------------------------------------------------------------------- settings store

pub struct MemSettings {
    pub values: Mutex<JsonMap>,
}

impl MemSettings {
    pub fn new() -> Self {
        Self {
            values: Mutex::new(
                setting_definitions()
                    .iter()
                    .map(|d| (d.key.clone(), d.default.clone()))
                    .collect(),
            ),
        }
    }
}

#[async_trait]
impl SettingsStore for MemSettings {
    async fn get(&self, key: &str) -> LaiResult<JsonValue> {
        Ok(self
            .values
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .unwrap_or(JsonValue::Null))
    }
    async fn set(&self, key: &str, value: JsonValue, _actor: &str) -> LaiResult<()> {
        self.values.lock().unwrap().insert(key.to_string(), value);
        Ok(())
    }
    async fn all(&self) -> LaiResult<JsonMap> {
        Ok(self.values.lock().unwrap().clone())
    }
}

// --------------------------------------------------------------------------- memory probe

pub struct FakeProbe;

impl SystemMemoryProbe for FakeProbe {
    fn system_memory(&self) -> SystemMemory {
        SystemMemory {
            total_bytes: 16 * GB,
            available_bytes: 9 * GB,
        }
    }
}

// --------------------------------------------------------------------------- engine

/// Shared knobs of every fake engine "process".
pub struct World {
    next_pid: AtomicI64,
    /// What the engines report as their footprint; negative = unknown.
    pub resident_bytes: AtomicI64,
    pub load_delay_ms: AtomicU64,
    pub broken_paths: Mutex<HashSet<String>>,
    /// What a model says, by a part of its path (else "t0 t1 ...").
    pub replies: Mutex<Vec<(String, ReplyFn)>>,
    /// Every generation: the model's path and the request.
    pub requests: Mutex<Vec<(String, GenerationRequest)>>,
    pub loads: Mutex<Vec<EngineLoadSpec>>,
    pub hosts: Mutex<Vec<Arc<FakeEngine>>>,
}

impl World {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            next_pid: AtomicI64::new(40_000),
            resident_bytes: AtomicI64::new(50_000_000),
            load_delay_ms: AtomicU64::new(0),
            broken_paths: Mutex::new(HashSet::new()),
            replies: Mutex::new(Vec::new()),
            requests: Mutex::new(Vec::new()),
            loads: Mutex::new(Vec::new()),
            hosts: Mutex::new(Vec::new()),
        })
    }

    /// Let the model whose path contains `name` answer with `reply`.
    pub fn reply(&self, name: &str, reply: &str) {
        let reply = reply.to_string();
        self.reply_with(name, move |_| reply.clone());
    }

    pub fn reply_with(
        &self,
        name: &str,
        reply: impl Fn(&GenerationRequest) -> String + Send + Sync + 'static,
    ) {
        let mut replies = self.replies.lock().unwrap();
        replies.retain(|(n, _)| n != name);
        replies.push((name.to_string(), Arc::new(reply)));
    }

    /// Prompts given to the model whose path contains `name`.
    pub fn prompts(&self, name: &str) -> Vec<Vec<ChatMessage>> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path.contains(name))
            .map(|(_, r)| r.messages.clone())
            .collect()
    }

    pub fn loads_of(&self, name: &str) -> usize {
        let loads = self.loads.lock().unwrap();
        loads.iter().filter(|s| s.path.contains(name)).count()
    }

    pub fn host_with_pid(&self, pid: i64) -> Arc<FakeEngine> {
        self.hosts
            .lock()
            .unwrap()
            .iter()
            .find(|h| h.pid == pid)
            .cloned()
            .expect("no engine with that pid")
    }

    pub fn alive_hosts(&self) -> usize {
        self.hosts
            .lock()
            .unwrap()
            .iter()
            .filter(|h| h.alive.load(Ordering::SeqCst))
            .count()
    }
}

pub type ReplyFn = Arc<dyn Fn(&GenerationRequest) -> String + Send + Sync>;

pub struct FakeEngine {
    me: Weak<FakeEngine>,
    world: Arc<World>,
    pub pid: i64,
    started: AtomicBool,
    alive: AtomicBool,
    path: Mutex<String>,
    handler: Mutex<Option<Arc<ExitHandler>>>,
    cancelled: Mutex<HashSet<Uuid>>,
}

impl FakeEngine {
    fn exit(&self, expected: bool, returncode: i64, detail: String) {
        if !self.alive.swap(false, Ordering::SeqCst) {
            return;
        }
        let handler = self.handler.lock().unwrap().clone();
        if let Some(handler) = handler {
            handler(EngineExit {
                pid: self.pid,
                returncode: Some(returncode),
                expected,
                detail,
            });
        }
    }

    /// SIGKILL from outside: the exit is unexpected.
    pub fn crash(&self) {
        self.exit(
            false,
            -9,
            "engine process exited unexpectedly (returncode -9)".into(),
        );
    }

    /// The process is gone but its exit has not been processed (a Mac asleep).
    pub fn die_silently(&self) {
        self.alive.store(false, Ordering::SeqCst);
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl EngineHost for FakeEngine {
    fn pid(&self) -> Option<i64> {
        self.started.load(Ordering::SeqCst).then_some(self.pid)
    }

    fn alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    async fn load(&self, spec: EngineLoadSpec) -> LaiResult<EngineInfo> {
        if self.started.swap(true, Ordering::SeqCst) {
            return Err(LaiError::conflict("this engine host has already been used"));
        }
        self.alive.store(true, Ordering::SeqCst);
        *self.path.lock().unwrap() = spec.path.clone();
        self.world.loads.lock().unwrap().push(spec.clone());
        let delay = self.world.load_delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        if !self.alive() {
            return Err(LaiError::model_load(
                "the engine process exited while loading",
            ));
        }
        if self.world.broken_paths.lock().unwrap().contains(&spec.path) {
            self.exit(true, 1, "load failed".into());
            return Err(LaiError::model_load("the engine could not load the model"));
        }
        Ok(EngineInfo {
            pid: self.pid,
            load_seconds: 0.0123,
            context_length: spec.context_length,
            constrains_json: false,
            dimensions: None,
            pooling: None,
        })
    }

    async fn generate(&self, request: GenerationRequest) -> LaiResult<ChunkStream> {
        if !self.alive() {
            return Err(LaiError::model_crashed(
                "the engine process exited unexpectedly",
            ));
        }
        let engine = self.me.upgrade().expect("engine");
        let path = self.path.lock().unwrap().clone();
        let endless = path.contains("endless");
        self.world
            .requests
            .lock()
            .unwrap()
            .push((path.clone(), request.clone()));
        let reply = self
            .world
            .replies
            .lock()
            .unwrap()
            .iter()
            .find(|(name, _)| path.contains(name))
            .map(|(_, reply)| reply(&request));
        if let Some(reply) = reply {
            let id = request.id;
            let chunk = move |text: String, finished: bool| GenerationChunk {
                id,
                text,
                finished,
                finish_reason: finished.then_some(FinishReason::Stop),
                prompt_tokens: finished.then_some(9),
                completion_tokens: finished.then_some(9),
            };
            let chars: Vec<char> = reply.chars().collect();
            let mut chunks: Vec<LaiResult<GenerationChunk>> = chars
                .chunks(5)
                .map(|c| Ok(chunk(c.iter().collect(), false)))
                .collect();
            chunks.push(Ok(chunk(String::new(), true)));
            return Ok(stream::iter(chunks).boxed());
        }
        let prompt_tokens: i64 = request
            .messages
            .iter()
            .map(|m| m.content.chars().count() as i64 / 4 + 1)
            .sum();
        let limit = if endless {
            request.max_tokens
        } else {
            request.max_tokens.min(5)
        };
        let natural = if request.max_tokens <= limit {
            FinishReason::Length
        } else {
            FinishReason::Stop
        };
        let id = request.id;
        let finish = move |reason: FinishReason, n: i64| GenerationChunk {
            id,
            text: String::new(),
            finished: true,
            finish_reason: Some(reason),
            prompt_tokens: Some(prompt_tokens),
            completion_tokens: Some(n),
        };
        Ok(
            stream::unfold(Some((engine, 0_i64)), move |state| async move {
                let (engine, n) = state?;
                tokio::time::sleep(Duration::from_millis(2)).await;
                if !engine.alive() {
                    let err = LaiError::model_crashed("the engine process exited unexpectedly");
                    return Some((Err(err), None));
                }
                if engine.cancelled.lock().unwrap().contains(&id) {
                    return Some((Ok(finish(FinishReason::Cancelled, n)), None));
                }
                if n >= limit {
                    return Some((Ok(finish(natural, n)), None));
                }
                let chunk = GenerationChunk {
                    id,
                    text: format!("t{n} "),
                    finished: false,
                    finish_reason: None,
                    prompt_tokens: None,
                    completion_tokens: None,
                };
                Some((Ok(chunk), Some((engine, n + 1))))
            })
            .boxed(),
        )
    }

    async fn cancel(&self, generation_id: Uuid) {
        self.cancelled.lock().unwrap().insert(generation_id);
    }

    async fn count_tokens(&self, messages: Vec<ChatMessage>) -> LaiResult<i64> {
        Ok(messages
            .iter()
            .map(|m| m.content.chars().count() as i64)
            .sum())
    }

    async fn count_texts(&self, texts: Vec<String>) -> LaiResult<Vec<i64>> {
        Ok(texts.iter().map(|t| t.chars().count() as i64).collect())
    }

    async fn shutdown(&self, _timeout: f64) {
        self.exit(true, 0, "unloaded".into());
    }

    fn kill(&self, reason: &str) {
        self.exit(true, -9, reason.to_string());
    }

    fn resident_bytes(&self) -> Option<i64> {
        if !self.alive() {
            return None;
        }
        let v = self.world.resident_bytes.load(Ordering::SeqCst);
        (v >= 0).then_some(v)
    }

    fn set_exit_handler(&self, handler: ExitHandler) {
        *self.handler.lock().unwrap() = Some(Arc::new(handler));
    }
}

pub struct FakeFactory(pub Arc<World>);

impl EngineHostFactory for FakeFactory {
    fn create(&self) -> Arc<dyn EngineHost> {
        let world = self.0.clone();
        let pid = world.next_pid.fetch_add(1, Ordering::SeqCst);
        let engine = Arc::new_cyclic(|me| FakeEngine {
            me: me.clone(),
            world: world.clone(),
            pid,
            started: AtomicBool::new(false),
            alive: AtomicBool::new(false),
            path: Mutex::new(String::new()),
            handler: Mutex::new(None),
            cancelled: Mutex::new(HashSet::new()),
        });
        world.hosts.lock().unwrap().push(engine.clone());
        engine
    }
}

// --------------------------------------------------------------------------- catalog

pub struct FakeCatalog {
    pub models: Mutex<Vec<ModelDescriptor>>,
}

impl FakeCatalog {
    pub fn new(models: Vec<ModelDescriptor>) -> Arc<Self> {
        Arc::new(Self {
            models: Mutex::new(models),
        })
    }

    pub fn add(&self, model: ModelDescriptor) {
        self.models.lock().unwrap().push(model);
    }
}

#[async_trait]
impl ModelCatalog for FakeCatalog {
    async fn discover(&self) -> LaiResult<Vec<ModelDescriptor>> {
        Ok(self.models.lock().unwrap().clone())
    }
    async fn describe_path(&self, path: &str) -> LaiResult<ModelDescriptor> {
        self.models
            .lock()
            .unwrap()
            .iter()
            .find(|m| m.path.as_deref() == Some(path))
            .cloned()
            .ok_or_else(|| LaiError::not_found("no model at that path"))
    }
    async fn register_custom(&self, descriptor: ModelDescriptor, _actor: &str) -> LaiResult<()> {
        self.add(descriptor);
        Ok(())
    }
    async fn unregister_custom(&self, model_id: &str) -> LaiResult<bool> {
        let mut models = self.models.lock().unwrap();
        let before = models.len();
        models.retain(|m| m.id != model_id);
        Ok(models.len() != before)
    }
}

/// A small llama-like model whose weights are `size` bytes (like the sparse GGUF files of the
/// Python tests, the estimator only looks at the size).
pub fn model(name: &str, size: i64) -> ModelDescriptor {
    let gguf = name.ends_with(".gguf");
    ModelDescriptor {
        id: format!("{}-{name}", if gguf { "gguf" } else { "mlx" }),
        display_name: name.to_string(),
        family: ModelFamily::Other,
        engine: if gguf {
            ModelEngine::LlamaCpp
        } else {
            ModelEngine::Mlx
        },
        format: if gguf {
            ModelFormat::Gguf
        } else {
            ModelFormat::Mlx
        },
        source: ModelSource::Managed,
        available: true,
        path: Some(format!("/models/{name}")),
        size_bytes: size,
        quantization: None,
        architecture: Some(ModelArchitecture {
            architecture: "llama".into(),
            layers: 2,
            kv_layers: 2,
            kv_heads: 2,
            key_dim: 64,
            value_dim: 64,
            hidden_size: 128,
            vocab_size: 1000,
            native_context_length: 32_768,
        }),
        note: None,
    }
}

pub fn small_params() -> InferenceParams {
    InferenceParams {
        temperature: 0.0,
        top_p: 1.0,
        top_k: 0,
        context_length: 2048,
        max_tokens: 64,
    }
}

pub fn endless_params() -> InferenceParams {
    InferenceParams {
        context_length: 32_768,
        max_tokens: 30_000,
        ..small_params()
    }
}

/// Poll `check` until it is true (panics after 10 s).
pub async fn wait_for<F, Fut>(mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    for _ in 0..1000 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition not reached in time");
}
