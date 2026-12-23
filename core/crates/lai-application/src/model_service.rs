//! Model Runtime service: a small pool of two model slots under one memory governor.
//!
//! * The **worker** slot holds the large local model. `model.*` requests act on it, and a
//!   `ModelService` stands for it (it derefs to the worker's [`ModelSlot`]), so everything that
//!   knows one local model keeps working.
//! * The **router** slot holds the tiny model that sorts requests and writes titles. It may stay
//!   warm while a chat is in use, takes at most [`ROUTER_MODEL_MAX_BYTES`], and yields its memory
//!   to the worker when the budget is short.
//!
//! Neither keeps a model that is not used: see [`ModelSlot::ensure`] and [`ModelSlot::set_idle`].
//! Methods defined here act on both slots (engine power, sleep and wake, pacing).

use std::ops::Deref;
use std::sync::Arc;

use async_trait::async_trait;

use lai_contracts::audit::AuditSink;
use lai_contracts::components::model_runtime::{
    EngineHostFactory, EngineOptions, InferenceParams, ModelCatalog,
};
use lai_contracts::components::routing::{ROUTER_MODEL_MAX_BYTES, ROUTER_PROCESS_MAX_BYTES};
use lai_contracts::config::ModelsConfig;
use lai_contracts::errors::LaiResult;
use lai_contracts::lifecycle::{Component, HealthCheck};

use crate::memory::ModelMemoryGovernor;
use crate::tasks::TaskRegistry;

pub use crate::model_slot::{
    engine_off_error, EngineOptionsSource, IdleKind, IdleSource, ModelSlot, PacingSource,
    ParamsSource, SlotHold, SlotProfile, SlotRole, StartupModelSource, StatusListener,
    SYSTEM_ACTOR,
};

/// Prompt batch of the tiny model: smaller buffers, and its prompts are short.
pub const ROUTER_BATCH_TOKENS: i64 = 128;
/// Engine process overhead assumed for the tiny model (the worker's assumption is made for
/// models many times its size).
const ROUTER_OVERHEAD_BYTES: i64 = 256 * 1024 * 1024;

/// The tiny model's window: a request (cut to size) and a one-line answer.
pub fn router_params() -> InferenceParams {
    InferenceParams {
        temperature: 0.0,
        top_p: 1.0,
        top_k: 1,
        context_length: 2048,
        max_tokens: 128,
    }
}

pub struct ModelService {
    worker: Arc<ModelSlot>,
    router: Arc<ModelSlot>,
}

impl Deref for ModelService {
    type Target = ModelSlot;

    fn deref(&self) -> &ModelSlot {
        &self.worker
    }
}

impl ModelService {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        catalog: Arc<dyn ModelCatalog>,
        host_factory: Arc<dyn EngineHostFactory>,
        governor: Arc<ModelMemoryGovernor>,
        tasks: TaskRegistry,
        audit: Arc<dyn AuditSink>,
        config: ModelsConfig,
        default_params: ParamsSource,
        startup_model: Option<StartupModelSource>,
    ) -> Arc<Self> {
        let slot = |profile, params, startup| {
            ModelSlot::new(
                catalog.clone(),
                host_factory.clone(),
                governor.clone(),
                tasks.clone(),
                audit.clone(),
                profile,
                params,
                startup,
            )
        };
        let router_config = ModelsConfig {
            engine_overhead_bytes: config.engine_overhead_bytes.min(ROUTER_OVERHEAD_BYTES),
            batch_tokens: config.batch_tokens.min(ROUTER_BATCH_TOKENS),
            ..config.clone()
        };
        Arc::new(Self {
            worker: slot(
                SlotProfile {
                    role: SlotRole::Worker,
                    config,
                    model_max_bytes: None,
                    process_max_bytes: None,
                },
                default_params,
                startup_model,
            ),
            router: slot(
                SlotProfile {
                    role: SlotRole::Router,
                    config: router_config,
                    model_max_bytes: Some(ROUTER_MODEL_MAX_BYTES),
                    process_max_bytes: Some(ROUTER_PROCESS_MAX_BYTES),
                },
                Arc::new(router_params),
                None,
            ),
        })
    }

    /// The large local model's slot.
    pub fn worker(&self) -> &Arc<ModelSlot> {
        &self.worker
    }

    /// The tiny model's slot.
    pub fn router(&self) -> &Arc<ModelSlot> {
        &self.router
    }

    pub fn set_engine_options(&self, source: EngineOptionsSource) {
        let worker = source.clone();
        self.worker.set_engine_options(worker);
        self.router.set_engine_options(Arc::new(move || {
            let mut options: EngineOptions = source();
            options.llama_cpp.batch_size = options.llama_cpp.batch_size.min(ROUTER_BATCH_TOKENS);
            options
        }));
    }

    /// The tiny model has its own pacing: it is quick and small, and every message waits for it.
    pub fn set_pacing(&self, worker: PacingSource, router: PacingSource) {
        self.worker.set_pacing(worker);
        self.router.set_pacing(router);
    }

    pub async fn apply_pacing(&self) {
        self.worker.apply_pacing().await;
        self.router.apply_pacing().await;
    }

    pub fn set_engine_source(&self, enabled: Arc<dyn Fn() -> bool + Send + Sync>) {
        self.worker.set_engine_source(enabled.clone());
        self.router.set_engine_source(enabled);
    }

    /// Turn the AI engine off or on (see [`ModelSlot::set_engine_enabled`]). The tiny model is not
    /// loaded again by this: the next request does that.
    pub async fn set_engine_enabled(
        &self,
        enabled: bool,
        fallback: Option<String>,
        actor: &str,
    ) -> i64 {
        self.router.set_engine_enabled(enabled, None, actor).await;
        self.worker
            .set_engine_enabled(enabled, fallback, actor)
            .await
    }

    /// A local generation is running or queued, in either slot.
    pub fn generating(&self) -> bool {
        self.worker.generating() || self.router.generating()
    }

    pub async fn suspend(&self) -> i64 {
        self.router.suspend().await + self.worker.suspend().await
    }

    pub async fn resume(&self) -> HealthCheck {
        self.router.resume().await;
        self.worker.resume().await
    }

    /// Process ids of the engines that are running.
    pub fn worker_pids(&self) -> Vec<i64> {
        [
            self.worker.status().worker_pid,
            self.router.status().worker_pid,
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

#[async_trait]
impl Component for ModelService {
    fn name(&self) -> &str {
        self.worker.name()
    }

    async fn start(&self) -> LaiResult<()> {
        self.router.start().await?;
        self.worker.start().await
    }

    async fn stop(&self) -> LaiResult<()> {
        let (router, worker) = tokio::join!(self.router.stop(), self.worker.stop());
        router.and(worker)
    }

    async fn check_health(&self) -> HealthCheck {
        // The tiny model is optional: its failure is not the app's.
        self.worker.check_health().await
    }
}
