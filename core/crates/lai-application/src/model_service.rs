//! Model Runtime service: one resident model, serialized transitions, strict memory cap.
//!
//! Rules enforced here:
//!
//! * At most one model is resident. `load` while another model is loaded is refused with
//!   `CONFLICT` (use `switch`); any transition while another transition runs is refused with
//!   `CONFLICT`. Two engines therefore never hold weights at the same time.
//! * Before a load, the full memory need (weights + KV cache + overhead + concurrent inference) is
//!   estimated and reserved; a model that does not fit the cap (≤ 15 GB) is refused with
//!   `MEMORY_CAP_EXCEEDED` and nothing is started.
//! * While a model is resident, the engine process's physical footprint is sampled. If it ever goes
//!   above the cap, the engine is killed and the model is reported as failed.
//! * A crashed engine fails in-flight generations with `MODEL_CRASHED`, frees its reservation and,
//!   if enabled, is restarted with the same model a bounded number of times.
//! * Generations are serialized (one at a time), with a bounded queue.
//! * While the system sleeps, generations are cancelled and new ones are refused with `SUSPENDED`.
//!
//! Differences from the Python service (behaviour is the same):
//!
//! * `generate` is `async` and returns the chunk stream once the request has left the queue and the
//!   engine started; the checks Python ran on the first iteration run when it is awaited. Dropping
//!   the stream (or the future) releases the generation slot, like closing the async generator.
//! * A load whose future is dropped (the IPC request was cancelled) is cleaned up by a drop guard:
//!   the engine is killed, the reservation released and the model reported as failed.
//! * `default_params` / `startup_model` are synchronous closures (the settings service answers them
//!   from memory anyway).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream::{self, StreamExt};
use indexmap::IndexSet;
use serde_json::json;
use tokio::runtime::Handle;
use tokio::sync::{Notify, OwnedMutexGuard, Semaphore};
use tokio::task::JoinHandle;
use uuid::Uuid;

use lai_contracts::audit::{AuditEvent, AuditOutcome, AuditSink};
use lai_contracts::base::{utc_now, Timestamp};
use lai_contracts::components::governor::InferencePacing;
use lai_contracts::components::model_runtime::{
    ChatMessage, ChunkStream, EngineExit, EngineHost, EngineHostFactory, EngineLoadSpec,
    EngineOptions, FinishReason, GenerationChunk, GenerationRequest, InferenceParams,
    MemoryEstimate, ModelCatalog, ModelDescriptor, ModelState, ModelStatus, SamplingOverrides,
};
use lai_contracts::config::ModelsConfig;
use lai_contracts::errors::{ErrorKind, LaiError, LaiResult};
use lai_contracts::lifecycle::{Component, HealthCheck};
use lai_contracts::tasks::{TaskKind, TaskState};
use lai_contracts::{JsonMap, JsonValue};

use crate::memory::{estimate_model_memory, reservation_requests, ModelMemoryGovernor};
use crate::tasks::{CancelCallback, TaskGuard, TaskRegistry, TrackOptions};
use crate::util::round_to;

pub const SYSTEM_ACTOR: &str = "core";

pub type ParamsSource = Arc<dyn Fn() -> InferenceParams + Send + Sync>;
/// Phase 8 inference pacing (the system Resource Governor's policy), read per generation.
pub type PacingSource = Arc<dyn Fn() -> InferencePacing + Send + Sync>;
/// Engine-specific load options (`inference.llama_cpp.*`, `inference.mlx.*`), read per load.
pub type EngineOptionsSource = Arc<dyn Fn() -> EngineOptions + Send + Sync>;
pub type StartupModelSource = Arc<dyn Fn() -> Option<String> + Send + Sync>;
pub type StatusListener = Arc<dyn Fn(&ModelStatus) + Send + Sync>;

#[derive(Default)]
struct ResidentState {
    loaded_at: Option<Timestamp>,
    measured: Option<i64>,
    peak: Option<i64>,
    monitor: Option<JoinHandle<()>>,
    cap_violation: Option<i64>,
    constrains_json: bool,
    generations: IndexSet<Uuid>,
    lease_ids: Vec<Uuid>,
}

struct Resident {
    model: ModelDescriptor,
    params: InferenceParams,
    estimate: MemoryEstimate,
    host: Arc<dyn EngineHost>,
    st: Mutex<ResidentState>,
}

impl Resident {
    fn st(&self) -> std::sync::MutexGuard<'_, ResidentState> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct Inner {
    state: ModelState,
    resident: Option<Arc<Resident>>,
    pending: Option<ModelDescriptor>,
    last_error: Option<String>,
    crash_count: i64,
    restarts_left: i64,
    queued: i64,
    suspended: bool,
    /// The user turned the AI engine off (`engine.enabled = false`): nothing loads, generates or
    /// restarts until it is turned back on.
    engine_off: bool,
    /// The model that was loaded when the engine was turned off (loaded again when it is turned on).
    resume_model: Option<String>,
    known: HashMap<String, ModelDescriptor>,
}

/// Every model operation while the AI engine is off. `SUSPENDED` with `reason = engine_off`, so
/// callers that wait out a sleeping Mac (the scheduler) wait for the engine the same way.
pub fn engine_off_error() -> LaiError {
    LaiError::suspended("the AI engine is off; turn it on to use the assistant")
        .detail("reason", "engine_off")
}

fn same(a: &Option<Arc<Resident>>, b: &Arc<Resident>) -> bool {
    a.as_ref().is_some_and(|a| Arc::ptr_eq(a, b))
}

pub struct ModelService {
    me: Weak<ModelService>,
    catalog: Arc<dyn ModelCatalog>,
    host_factory: Arc<dyn EngineHostFactory>,
    governor: Arc<ModelMemoryGovernor>,
    tasks: TaskRegistry,
    audit: Arc<dyn AuditSink>,
    config: ModelsConfig,
    default_params: ParamsSource,
    startup_model: Option<StartupModelSource>,
    /// Reads `engine.enabled` when the service starts (the settings are loaded by then).
    engine_source: Mutex<Option<Arc<dyn Fn() -> bool + Send + Sync>>>,
    inner: Mutex<Inner>,
    transition: Arc<tokio::sync::Mutex<()>>,
    generation_slot: Arc<Semaphore>,
    background: Mutex<Vec<JoinHandle<()>>>,
    listeners: Mutex<Vec<StatusListener>>,
    pacing: std::sync::RwLock<Option<PacingSource>>,
    engine_options: std::sync::RwLock<Option<EngineOptionsSource>>,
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
        let service = Arc::new_cyclic(|me: &Weak<ModelService>| ModelService {
            me: me.clone(),
            catalog,
            host_factory,
            governor: governor.clone(),
            tasks,
            audit,
            inner: Mutex::new(Inner {
                state: ModelState::Unloaded,
                resident: None,
                pending: None,
                last_error: None,
                crash_count: 0,
                restarts_left: config.max_crash_restarts,
                queued: 0,
                suspended: false,
                engine_off: false,
                resume_model: None,
                known: HashMap::new(),
            }),
            transition: Arc::new(tokio::sync::Mutex::new(())),
            generation_slot: Arc::new(Semaphore::new(
                usize::try_from(config.parallel_generations.max(1)).unwrap_or(1),
            )),
            config,
            default_params,
            startup_model,
            engine_source: Mutex::new(None),
            background: Mutex::new(Vec::new()),
            listeners: Mutex::new(Vec::new()),
            pacing: std::sync::RwLock::new(None),
            engine_options: std::sync::RwLock::new(None),
        });
        let weak = Arc::downgrade(&service);
        governor.set_measured_source(Arc::new(move || {
            weak.upgrade().and_then(|svc| svc.measure_now())
        }));
        service
    }

    /// Where `load` reads the engine-specific options (defaults when unset).
    pub fn set_engine_options(&self, source: EngineOptionsSource) {
        *self.engine_options.write().expect("engine options lock") = Some(source);
    }

    fn current_engine_options(&self) -> EngineOptions {
        self.engine_options
            .read()
            .expect("engine options lock")
            .as_ref()
            .map(|source| source())
            .unwrap_or_default()
    }

    /// Pace generations by `source` (the Resource Governor): a delay before each one starts and a
    /// smaller token limit under pressure. Never raises a limit.
    pub fn set_pacing(&self, source: PacingSource) {
        *self.pacing.write().unwrap_or_else(|e| e.into_inner()) = Some(source);
    }

    fn current_pacing(&self) -> InferencePacing {
        self.pacing
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or(InferencePacing::NONE, |p| p())
    }

    /// Apply the current pacing to the generations already running (called when the Resource
    /// Governor's level or `inference.effort` changes): their pause between steps follows the new level at once.
    pub async fn apply_pacing(&self) {
        let pacing = self.current_pacing();
        let Some(resident) = self.resident() else {
            return;
        };
        let running: Vec<Uuid> = resident.st().generations.iter().copied().collect();
        for id in running {
            resident
                .host
                .set_pace(id, pacing.token_pause_ms, pacing.duty_percent)
                .await;
        }
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn resident(&self) -> Option<Arc<Resident>> {
        self.inner().resident.clone()
    }

    fn set_state(&self, state: ModelState) {
        self.inner().state = state;
    }

    pub fn governor(&self) -> &Arc<ModelMemoryGovernor> {
        &self.governor
    }

    pub fn tasks(&self) -> &TaskRegistry {
        &self.tasks
    }

    /// Live reading of the engine process (falls back to the monitor's last sample).
    fn measure_now(&self) -> Option<i64> {
        let resident = self.resident()?;
        resident
            .host
            .resident_bytes()
            .or_else(|| resident.st().measured)
    }

    // ------------------------------------------------------------------ queries

    pub fn add_listener(&self, listener: StatusListener) {
        self.listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(listener);
    }

    fn changed(&self) {
        let status = self.status();
        let listeners = self
            .listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for listener in listeners {
            listener(&status);
        }
    }

    pub fn status(&self) -> ModelStatus {
        let inner = self.inner();
        let resident = inner.resident.as_ref();
        let model = resident
            .map(|r| r.model.clone())
            .or_else(|| inner.pending.clone());
        let st = resident.map(|r| r.st());
        ModelStatus {
            state: inner.state,
            model,
            params: resident.map(|r| r.params.clone()),
            estimate: resident.map(|r| r.estimate.clone()),
            measured_bytes: st.as_ref().and_then(|s| s.measured),
            peak_measured_bytes: st.as_ref().and_then(|s| s.peak),
            worker_pid: resident.and_then(|r| r.host.pid()),
            active_generations: st.as_ref().map_or(0, |s| s.generations.len() as i64),
            queued_generations: inner.queued,
            loaded_at: st.as_ref().and_then(|s| s.loaded_at),
            last_error: inner.last_error.clone(),
            crash_count: inner.crash_count,
        }
    }

    pub async fn list_models(&self) -> LaiResult<Vec<ModelDescriptor>> {
        let models = self.catalog.discover().await?;
        self.inner().known = models.iter().map(|m| (m.id.clone(), m.clone())).collect();
        Ok(models)
    }

    async fn find(&self, model_id: &str) -> LaiResult<ModelDescriptor> {
        self.list_models().await?;
        let found = self.inner().known.get(model_id).cloned();
        let Some(found) = found else {
            return Err(LaiError::not_found("model not found").detail("model_id", model_id));
        };
        if !found.available || found.path.is_none() {
            return Err(
                LaiError::model_load("model files are not available on this Mac")
                    .detail("model_id", model_id)
                    .detail("note", found.note.clone()),
            );
        }
        Ok(found)
    }

    pub async fn estimate(
        &self,
        model_id: &str,
        params: Option<InferenceParams>,
    ) -> LaiResult<MemoryEstimate> {
        let model = self.find(model_id).await?;
        let effective = params.unwrap_or_else(|| (self.default_params)());
        estimate_model_memory(
            &model,
            &effective,
            &self.config,
            self.governor.budget_bytes(),
        )
    }

    // ------------------------------------------------------------------ transitions

    fn begin_transition(&self) -> LaiResult<OwnedMutexGuard<()>> {
        self.transition.clone().try_lock_owned().map_err(|_| {
            LaiError::conflict("another model operation is in progress")
                .detail("state", self.inner().state.as_str())
        })
    }

    pub async fn load(
        &self,
        model_id: &str,
        params: Option<InferenceParams>,
        actor: &str,
        request_id: Option<Uuid>,
    ) -> LaiResult<ModelStatus> {
        let _transition = self.begin_transition()?;
        if let Some(resident) = self.resident() {
            let effective = params.clone().unwrap_or_else(|| resident.params.clone());
            if resident.model.id == model_id && effective == resident.params {
                return Ok(self.status());
            }
            return Err(LaiError::conflict(
                "another model is already loaded; unload it first or use model.switch",
            )
            .detail("loaded_model_id", resident.model.id.clone())
            .detail("requested_model_id", model_id));
        }
        self.load_locked(model_id, params, actor, request_id)
            .await?;
        Ok(self.status())
    }

    pub async fn unload(&self, actor: &str, request_id: Option<Uuid>) -> LaiResult<ModelStatus> {
        let _transition = self.begin_transition()?;
        {
            let _task = self.tasks.track(
                TaskKind::ModelUnload,
                "Unloading model",
                TrackOptions::new(request_id, Some(actor)),
            );
            self.unload_locked(actor, "requested", request_id).await?;
        }
        Ok(self.status())
    }

    pub async fn switch(
        &self,
        model_id: &str,
        params: Option<InferenceParams>,
        actor: &str,
        request_id: Option<Uuid>,
    ) -> LaiResult<ModelStatus> {
        let _transition = self.begin_transition()?;
        let target = self.find(model_id).await?;
        let effective = params.unwrap_or_else(|| (self.default_params)());
        let estimate = estimate_model_memory(
            &target,
            &effective,
            &self.config,
            self.governor.budget_bytes(),
        )?;
        if !estimate.fits {
            // Refuse before touching the current model.
            return Err(Self::cap_error(&target, &estimate));
        }
        let previous = self.resident();
        if let Some(previous) = &previous {
            if previous.model.id == model_id && previous.params == effective {
                return Ok(self.status());
            }
        }
        {
            let _task = self.tasks.track(
                TaskKind::ModelSwitch,
                &format!("Switching to {}", target.display_name),
                TrackOptions::new(request_id, Some(actor)),
            );
            let prev_spec = previous.map(|p| (p.model.id.clone(), p.params.clone()));
            self.unload_locked(actor, &format!("switching to {model_id}"), request_id)
                .await?;
            if let Err(mut exc) = self
                .load_locked(model_id, Some(effective), actor, request_id)
                .await
            {
                if exc.is(ErrorKind::RequestCancelled) {
                    return Err(exc); // Python: CancelledError is not an LAIError
                }
                let mut rolled_back = false;
                if let Some((prev_id, prev_params)) = &prev_spec {
                    match self
                        .load_locked(prev_id, Some(prev_params.clone()), actor, request_id)
                        .await
                    {
                        Ok(()) => rolled_back = true,
                        Err(rollback_exc) => log::error!(
                            "model.switch_rollback_failed error={}",
                            rollback_exc.message
                        ),
                    }
                }
                exc.details
                    .insert("rolled_back".to_string(), JsonValue::Bool(rolled_back));
                if let Some((prev_id, _)) = &prev_spec {
                    exc.details
                        .insert("previous_model_id".to_string(), json!(prev_id));
                }
                return Err(exc);
            }
        }
        Ok(self.status())
    }

    fn cap_error(model: &ModelDescriptor, estimate: &MemoryEstimate) -> LaiError {
        LaiError::memory_cap_exceeded("the model does not fit the model memory cap")
            .detail("model_id", model.id.clone())
            .detail("estimated_bytes", estimate.total_bytes)
            .detail("budget_bytes", estimate.budget_bytes)
            .detail("weights_bytes", estimate.weights_bytes)
            .detail("kv_cache_bytes", estimate.kv_cache_bytes)
            .detail("overhead_bytes", estimate.overhead_bytes)
            .detail("inference_bytes", estimate.inference_bytes)
    }

    async fn load_locked(
        &self,
        model_id: &str,
        params: Option<InferenceParams>,
        actor: &str,
        request_id: Option<Uuid>,
    ) -> LaiResult<()> {
        if self.inner().engine_off {
            return Err(engine_off_error());
        }
        let model = self.find(model_id).await?;
        let effective = params.unwrap_or_else(|| (self.default_params)());
        let native = model.architecture.as_ref().map(|a| a.native_context_length);
        if let Some(native) = native {
            if effective.context_length > native {
                return Err(
                    LaiError::protocol("context_length exceeds what the model supports")
                        .detail("model_id", model.id.clone())
                        .detail("context_length", effective.context_length)
                        .detail("native_context_length", native),
                );
            }
        }
        let estimate = estimate_model_memory(
            &model,
            &effective,
            &self.config,
            self.governor.budget_bytes(),
        )?;
        if !estimate.fits {
            self.record(
                "model.load",
                actor,
                AuditOutcome::Denied,
                request_id,
                details([
                    ("model_id", json!(model.id)),
                    ("reason", json!("memory_cap")),
                    ("estimated_bytes", json!(estimate.total_bytes)),
                    ("budget_bytes", json!(estimate.budget_bytes)),
                ]),
            )
            .await;
            return Err(Self::cap_error(&model, &estimate));
        }
        let leases = self
            .governor
            .reserve(reservation_requests(
                &format!("model:{}", model.id),
                &estimate,
            ))
            .await?;
        let host = self.host_factory.create();
        let resident = Arc::new(Resident {
            model: model.clone(),
            params: effective.clone(),
            estimate: estimate.clone(),
            host: host.clone(),
            st: Mutex::new(ResidentState {
                lease_ids: leases.iter().map(|l| l.id).collect(),
                ..ResidentState::default()
            }),
        });
        let runtime = Handle::current();
        {
            let me = self.me.clone();
            let weak_resident = Arc::downgrade(&resident);
            let runtime = runtime.clone();
            host.set_exit_handler(Box::new(move |exit| {
                if let (Some(svc), Some(resident)) = (me.upgrade(), weak_resident.upgrade()) {
                    svc.on_engine_exit(&resident, exit, &runtime);
                }
            }));
        }
        {
            let mut inner = self.inner();
            inner.resident = Some(resident.clone());
            inner.pending = None;
            inner.last_error = None;
            inner.state = ModelState::Loading;
        }
        self.changed();

        let cancel_signal = Arc::new(Notify::new());
        let cancel_load: CancelCallback = {
            let host = host.clone();
            let signal = cancel_signal.clone();
            Arc::new(move || {
                host.kill("load cancelled");
                signal.notify_one();
                Box::pin(async {})
            })
        };
        let monitor = tokio::spawn(Self::monitor(
            self.me.clone(),
            resident.clone(),
            Duration::from_millis(self.config.memory_sample_interval_ms.max(1) as u64),
        ));
        resident.st().monitor = Some(monitor);
        let mut cleanup = LoadCleanup {
            service: self.me.clone(),
            resident: resident.clone(),
            actor: actor.to_string(),
            request_id,
            armed: true,
        };
        let result = {
            let _task = self.tasks.track(
                TaskKind::ModelLoad,
                &format!("Loading {}", model.display_name),
                TrackOptions::new(request_id, Some(actor)).cancel(cancel_load),
            );
            let spec = EngineLoadSpec {
                engine: model.engine,
                format: model.format,
                path: model.path.clone().unwrap_or_default(),
                context_length: effective.context_length,
                memory_limit_bytes: estimate.budget_bytes,
                embedding: false,
                options: self.current_engine_options(),
            };
            tokio::select! {
                result = host.load(spec) => result,
                _ = cancel_signal.notified() => Err(LaiError::cancelled("load cancelled")),
            }
        };
        cleanup.armed = false;
        let info = match result {
            Ok(info) => info,
            Err(exc) => {
                let violation = resident.st().cap_violation;
                self.discard(&resident);
                let error = match violation {
                    Some(measured) => LaiError::memory_cap_exceeded(
                        "the engine exceeded the model memory cap while loading and was stopped",
                    )
                    .detail("model_id", model.id.clone())
                    .detail("measured_bytes", measured)
                    .detail("budget_bytes", estimate.budget_bytes),
                    None => exc,
                };
                {
                    let mut inner = self.inner();
                    inner.state = ModelState::Failed;
                    inner.last_error = Some(error.message.clone());
                }
                self.changed();
                self.record(
                    "model.load",
                    actor,
                    AuditOutcome::Failure,
                    request_id,
                    details([
                        ("model_id", json!(model.id)),
                        ("error", json!(error.message)),
                    ]),
                )
                .await;
                return Err(error);
            }
        };
        {
            let mut st = resident.st();
            st.loaded_at = Some(utc_now());
            st.constrains_json = info.constrains_json;
        }
        {
            let mut inner = self.inner();
            inner.state = ModelState::Ready;
            if actor != SYSTEM_ACTOR {
                inner.restarts_left = self.config.max_crash_restarts;
            }
        }
        self.changed();
        self.record(
            "model.load",
            actor,
            AuditOutcome::Success,
            request_id,
            details([
                ("model_id", json!(model.id)),
                ("engine", json!(model.engine.as_str())),
                ("load_seconds", json!(round_to(info.load_seconds, 3))),
                ("estimated_bytes", json!(estimate.total_bytes)),
                ("context_length", json!(effective.context_length)),
            ]),
        )
        .await;
        Ok(())
    }

    async fn unload_locked(
        &self,
        actor: &str,
        reason: &str,
        request_id: Option<Uuid>,
    ) -> LaiResult<()> {
        let Some(resident) = self.resident() else {
            let reset = {
                let mut inner = self.inner();
                if matches!(inner.state, ModelState::Failed | ModelState::Crashed) {
                    inner.state = ModelState::Unloaded;
                    true
                } else {
                    false
                }
            };
            if reset {
                self.changed();
            }
            return Ok(());
        };
        self.set_state(ModelState::Unloading);
        self.changed();
        let generations: Vec<Uuid> = resident.st().generations.iter().copied().collect();
        for gen_id in generations {
            resident.host.cancel(gen_id).await;
        }
        resident
            .host
            .shutdown(self.config.shutdown_timeout_seconds)
            .await;
        self.discard(&resident);
        self.set_state(ModelState::Unloaded);
        self.changed();
        let peak = resident.st().peak;
        self.record(
            "model.unload",
            actor,
            AuditOutcome::Success,
            request_id,
            details([
                ("model_id", json!(resident.model.id)),
                ("reason", json!(reason)),
                ("peak_measured_bytes", json!(peak)),
            ]),
        )
        .await;
        Ok(())
    }

    /// Stop the monitor, kill the engine if it still runs, free the reservation and forget the
    /// resident. Synchronous (Python awaited the monitor's cancellation and the governor's lock;
    /// neither needs to wait here), so drop guards can use it too.
    fn discard(&self, resident: &Arc<Resident>) {
        let (monitor, lease_ids) = {
            let mut st = resident.st();
            // A monitor that found a cap violation finishes by itself right after its audit write.
            let monitor = if st.cap_violation.is_none() {
                st.monitor.take()
            } else {
                None
            };
            (monitor, std::mem::take(&mut st.lease_ids))
        };
        if let Some(monitor) = monitor {
            let current = tokio::task::try_id();
            if current != Some(monitor.id()) {
                monitor.abort();
            }
        }
        if resident.host.alive() {
            resident.host.kill("discarded");
        }
        self.governor.release_now(&lease_ids);
        let mut inner = self.inner();
        if same(&inner.resident, resident) {
            inner.resident = None;
        }
    }

    // ------------------------------------------------------------------ memory monitor

    async fn monitor(service: Weak<ModelService>, resident: Arc<Resident>, interval: Duration) {
        loop {
            {
                let Some(svc) = service.upgrade() else {
                    return;
                };
                if let Some(measured) = resident.host.resident_bytes() {
                    {
                        let mut st = resident.st();
                        st.measured = Some(measured);
                        st.peak = Some(st.peak.unwrap_or(0).max(measured));
                    }
                    let budget = svc.governor.budget_bytes();
                    if measured > budget {
                        resident.st().cap_violation = Some(measured);
                        log::error!(
                            "model.memory_cap_kill model_id={} measured_bytes={measured} budget_bytes={budget}",
                            resident.model.id
                        );
                        resident.host.kill("memory cap exceeded");
                        svc.record(
                            "model.memory_cap_kill",
                            SYSTEM_ACTOR,
                            AuditOutcome::Failure,
                            None,
                            details([
                                ("model_id", json!(resident.model.id)),
                                ("measured_bytes", json!(measured)),
                                ("budget_bytes", json!(budget)),
                            ]),
                        )
                        .await;
                        return;
                    }
                }
            }
            tokio::time::sleep(interval).await;
        }
    }

    // ------------------------------------------------------------------ crash handling

    fn on_engine_exit(&self, resident: &Arc<Resident>, exit: EngineExit, runtime: &Handle) {
        {
            let inner = self.inner();
            if !same(&inner.resident, resident) {
                return;
            }
            if exit.expected && resident.st().cap_violation.is_none() {
                return; // unload / cancelled load: the initiator cleans up
            }
            if inner.state == ModelState::Loading {
                return; // the load call sees the failure and cleans up
            }
        }
        let Some(svc) = self.me.upgrade() else {
            return;
        };
        let resident = resident.clone();
        self.spawn_on(
            runtime,
            async move { svc.handle_crash(resident, exit).await },
        );
    }

    async fn handle_crash(self: Arc<Self>, resident: Arc<Resident>, exit: EngineExit) {
        if !same(&self.inner().resident, &resident) {
            return;
        }
        let cap = resident.st().cap_violation;
        self.discard(&resident);
        let last_error = {
            let mut inner = self.inner();
            match cap {
                Some(measured) => {
                    inner.state = ModelState::Failed;
                    inner.last_error = Some(format!(
                        "stopped: measured {measured} bytes exceeded the {} byte cap",
                        self.governor.budget_bytes()
                    ));
                }
                None => {
                    inner.crash_count += 1;
                    inner.state = ModelState::Crashed;
                    inner.last_error = Some(exit.detail.clone());
                }
            }
            inner.pending = Some(resident.model.clone());
            inner.last_error.clone()
        };
        self.changed();
        self.record(
            "model.crash",
            SYSTEM_ACTOR,
            AuditOutcome::Failure,
            None,
            details([
                ("model_id", json!(resident.model.id)),
                ("returncode", json!(exit.returncode)),
                ("detail", json!(last_error)),
            ]),
        )
        .await;
        let restart = {
            let mut inner = self.inner();
            if cap.is_none()
                && self.config.auto_restart_on_crash
                && inner.restarts_left > 0
                && !inner.suspended
                && !inner.engine_off
            {
                inner.restarts_left -= 1;
                true
            } else {
                false
            }
        };
        if restart {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let idle = {
                let inner = self.inner();
                inner.resident.is_none() && inner.state == ModelState::Crashed
            };
            if idle {
                if let Ok(_transition) = self.transition.clone().try_lock_owned() {
                    if let Err(exc) = self
                        .load_locked(
                            &resident.model.id,
                            Some(resident.params.clone()),
                            SYSTEM_ACTOR,
                            None,
                        )
                        .await
                    {
                        log::error!("model.restart_failed error={}", exc.message);
                    }
                }
            }
        }
    }

    fn spawn_on<F>(&self, runtime: &Handle, future: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let task = runtime.spawn(future);
        let mut background = self.background.lock().unwrap_or_else(|e| e.into_inner());
        background.retain(|t| !t.is_finished());
        background.push(task);
    }

    fn spawn<F>(&self, future: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        self.spawn_on(&Handle::current(), future);
    }

    // ------------------------------------------------------------------ tokenizer

    fn ready_resident(&self) -> LaiResult<Arc<Resident>> {
        let inner = self.inner();
        match &inner.resident {
            Some(r) if r.st().loaded_at.is_some() && r.host.alive() => Ok(r.clone()),
            _ if inner.engine_off => Err(engine_off_error()),
            _ => Err(LaiError::model_not_loaded("no model is loaded")
                .detail("state", inner.state.as_str())),
        }
    }

    fn loaded(&self) -> Option<Arc<Resident>> {
        self.resident().filter(|r| r.st().loaded_at.is_some())
    }

    pub fn loaded_model_id(&self) -> Option<String> {
        self.loaded().map(|r| r.model.id.clone())
    }

    pub fn context_length(&self) -> Option<i64> {
        self.loaded().map(|r| r.params.context_length)
    }

    pub fn max_tokens(&self) -> Option<i64> {
        self.loaded().map(|r| r.params.max_tokens)
    }

    pub fn constrains_json(&self) -> bool {
        self.resident().is_some_and(|r| r.st().constrains_json)
    }

    /// Prompt tokens of `messages` measured by the loaded model's tokenizer and chat template.
    pub async fn count_tokens(&self, messages: Vec<ChatMessage>) -> LaiResult<i64> {
        self.ready_resident()?.host.count_tokens(messages).await
    }

    pub async fn count_texts(&self, texts: Vec<String>) -> LaiResult<Vec<i64>> {
        self.ready_resident()?.host.count_texts(texts).await
    }

    // ------------------------------------------------------------------ generation

    /// Queue a generation and start it; the returned stream yields the engine's chunks (the last
    /// one has `finished = true`). Python defaults: `title = "Generating reply"`.
    pub async fn generate(
        &self,
        messages: Vec<ChatMessage>,
        overrides: Option<SamplingOverrides>,
        actor: &str,
        request_id: Option<Uuid>,
        title: &str,
        json_schema: Option<String>,
    ) -> LaiResult<ChunkStream> {
        let resident_at_start = {
            let inner = self.inner();
            if inner.engine_off {
                return Err(engine_off_error());
            }
            if inner.suspended {
                return Err(LaiError::suspended(
                    "the system is going to sleep; try again after wake",
                ));
            }
            let resident = match &inner.resident {
                Some(r) if matches!(inner.state, ModelState::Ready | ModelState::Generating) => {
                    r.clone()
                }
                _ => {
                    return Err(LaiError::model_not_loaded("no model is loaded")
                        .detail("state", inner.state.as_str()));
                }
            };
            if inner.queued >= self.config.max_queued_generations {
                return Err(LaiError::resource_exhausted("too many queued generations")
                    .detail("queued", inner.queued));
            }
            resident
        };
        let gen_id = Uuid::new_v4();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel: CancelCallback = {
            let cancelled = cancelled.clone();
            let resident = resident_at_start.clone();
            Arc::new(move || {
                cancelled.store(true, Ordering::SeqCst);
                let resident = resident.clone();
                Box::pin(async move {
                    let running = resident.st().generations.contains(&gen_id);
                    if running {
                        resident.host.cancel(gen_id).await;
                    }
                })
            })
        };
        let task = self.tasks.track(
            TaskKind::Generation,
            title,
            TrackOptions::new(request_id, Some(actor))
                .cancel(cancel)
                .state(TaskState::Queued),
        );
        let permit = {
            self.inner().queued += 1;
            let _queued = QueuedGuard {
                service: self.me.clone(),
            };
            self.changed();
            self.generation_slot
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| LaiError::shutting_down("the model service is stopping"))?
        };
        // Pacing under system pressure: wait (holding the slot, so queued generations are spaced
        // too) before the engine starts. A cancel during the wait ends the request below.
        let pacing = self.current_pacing();
        if pacing.delay_ms > 0 && !cancelled.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(pacing.delay_ms as u64)).await;
        }
        let resident = {
            let inner = self.inner();
            if !same(&inner.resident, &resident_at_start) {
                return Err(LaiError::model_not_loaded(
                    "the model changed while the request was queued",
                ));
            }
            if inner.engine_off {
                return Err(engine_off_error());
            }
            if inner.suspended {
                return Err(LaiError::suspended(
                    "the system is going to sleep; try again after wake",
                ));
            }
            resident_at_start
        };
        if cancelled.load(Ordering::SeqCst) {
            drop((permit, task));
            let chunk = GenerationChunk {
                id: gen_id,
                text: String::new(),
                finished: true,
                finish_reason: Some(FinishReason::Cancelled),
                prompt_tokens: Some(0),
                completion_tokens: Some(0),
            };
            return Ok(stream::iter([Ok(chunk)]).boxed());
        }
        let params = &resident.params;
        let o = overrides.unwrap_or_default();
        let request = GenerationRequest {
            id: gen_id,
            messages,
            temperature: o.temperature.unwrap_or(params.temperature),
            top_p: o.top_p.unwrap_or(params.top_p),
            top_k: o.top_k.unwrap_or(params.top_k),
            max_tokens: pacing.max_tokens(
                o.max_tokens
                    .unwrap_or(params.max_tokens)
                    .min(params.context_length - 1),
            ),
            json_schema,
            pace_ms: pacing.token_pause_ms,
            duty_percent: pacing.duty_percent,
        };
        resident.st().generations.insert(gen_id);
        self.set_state(ModelState::Generating);
        self.tasks.update(task.id(), Some(TaskState::Running), None);
        self.changed();
        let guard = GenerationGuard {
            service: self.me.clone(),
            resident: resident.clone(),
            gen_id,
            _permit: permit,
            _task: task,
        };
        let inner_stream = resident.host.generate(request).await?;
        Ok(
            stream::unfold(Some((guard, inner_stream)), |state| async move {
                let (guard, mut chunks) = state?;
                let item = chunks.next().await?;
                Some((item, Some((guard, chunks))))
            })
            .boxed(),
        )
    }

    // ------------------------------------------------------------------ power

    /// False once the user turned the AI engine off.
    pub fn engine_enabled(&self) -> bool {
        !self.inner().engine_off
    }

    /// The state read from `engine.enabled` at startup, before any component starts (no audit,
    /// nothing to stop yet).
    pub fn set_engine_enabled_initial(&self, enabled: bool) {
        self.inner().engine_off = !enabled;
    }

    /// Where the persisted `engine.enabled` is read when the service starts (before the startup
    /// load), so "off" survives a restart.
    pub fn set_engine_source(&self, enabled: Arc<dyn Fn() -> bool + Send + Sync>) {
        *self.engine_source.lock().unwrap_or_else(|e| e.into_inner()) = Some(enabled);
    }

    /// Turn the AI engine off or on (`engine.enabled`).
    ///
    /// Off: refuse every new load and generation, cancel the running ones, wait for a model
    /// operation in progress, then stop the engine process and free its memory reservation. Crash
    /// restarts and the startup load stay off. Returns the number of cancelled generations.
    ///
    /// On: accept work again and load the model that was loaded when the engine was turned off
    /// (else `fallback`, usually `model.default_id`) in the background.
    pub async fn set_engine_enabled(
        &self,
        enabled: bool,
        fallback: Option<String>,
        actor: &str,
    ) -> i64 {
        if enabled {
            let reload = {
                let mut inner = self.inner();
                if !inner.engine_off {
                    return 0;
                }
                inner.engine_off = false;
                inner.resume_model.take().or(fallback)
            };
            self.changed();
            self.record(
                "engine.on",
                actor,
                AuditOutcome::Success,
                None,
                details([("reload_model_id", json!(reload))]),
            )
            .await;
            if let (Some(model_id), Some(svc)) = (reload, self.me.upgrade()) {
                self.spawn(async move { svc.load_on_startup(model_id).await });
            }
            return 0;
        }
        {
            let mut inner = self.inner();
            if inner.engine_off {
                return 0;
            }
            inner.engine_off = true;
            inner.resume_model = inner
                .resident
                .as_ref()
                .map(|r| r.model.id.clone())
                .or_else(|| inner.pending.as_ref().map(|m| m.id.clone()));
        }
        let mut cancelled = 0;
        if let Some(resident) = self.resident() {
            let generations: Vec<Uuid> = resident.st().generations.iter().copied().collect();
            for gen_id in generations {
                resident.host.cancel(gen_id).await;
                cancelled += 1;
            }
        }
        // A load in progress finishes (or fails) first; then nothing is resident any more.
        let _transition = self.transition.lock().await;
        let result = self.unload_locked(actor, "engine off", None).await;
        {
            let mut inner = self.inner();
            if inner.resident.is_none() {
                inner.state = ModelState::Unloaded;
                inner.pending = None;
            }
        }
        self.changed();
        self.record(
            "engine.off",
            actor,
            if result.is_ok() {
                AuditOutcome::Success
            } else {
                AuditOutcome::Failure
            },
            None,
            details([("cancelled_generations", json!(cancelled))]),
        )
        .await;
        if let Err(err) = result {
            log::error!("engine.off_unload_failed error={}", err.message);
        }
        cancelled
    }

    pub fn suspended(&self) -> bool {
        self.inner().suspended
    }

    /// A chat generation is running or queued (background embedding work yields to it).
    pub fn generating(&self) -> bool {
        let inner = self.inner();
        inner.queued > 0
            || inner
                .resident
                .as_ref()
                .is_some_and(|r| !r.st().generations.is_empty())
    }

    /// System is going to sleep: cancel running generations and refuse new ones.
    pub async fn suspend(&self) -> i64 {
        self.inner().suspended = true;
        let mut cancelled = 0;
        if let Some(resident) = self.resident() {
            let generations: Vec<Uuid> = resident.st().generations.iter().copied().collect();
            for gen_id in generations {
                resident.host.cancel(gen_id).await;
                cancelled += 1;
            }
        }
        self.record(
            "system.sleep",
            SYSTEM_ACTOR,
            AuditOutcome::Success,
            None,
            details([("cancelled_generations", json!(cancelled))]),
        )
        .await;
        cancelled
    }

    pub async fn resume(&self) -> HealthCheck {
        let dead = {
            let mut inner = self.inner();
            inner.suspended = false;
            match &inner.resident {
                Some(r)
                    if !r.host.alive()
                        && matches!(inner.state, ModelState::Ready | ModelState::Generating) =>
                {
                    Some(r.clone())
                }
                _ => None,
            }
        };
        if let (Some(resident), Some(svc)) = (dead, self.me.upgrade()) {
            // The engine died while the Mac slept and the exit was not processed yet.
            let exit = EngineExit {
                pid: resident.host.pid().unwrap_or(0),
                returncode: None,
                expected: false,
                detail: "engine not running after wake".to_string(),
            };
            self.spawn(async move { svc.handle_crash(resident, exit).await });
        }
        let health = self.check_health_now();
        let state = self.inner().state;
        self.record(
            "system.wake",
            SYSTEM_ACTOR,
            AuditOutcome::Success,
            None,
            details([("model_state", json!(state.as_str()))]),
        )
        .await;
        health
    }

    fn check_health_now(&self) -> HealthCheck {
        let inner = self.inner();
        if inner.state == ModelState::Crashed {
            return HealthCheck::failing(format!(
                "engine crashed: {}",
                inner.last_error.as_deref().unwrap_or("None")
            ));
        }
        match &inner.resident {
            Some(r) if !r.host.alive() && inner.state == ModelState::Ready => {
                HealthCheck::failing("engine process is not running")
            }
            Some(r) => HealthCheck::ok_with(format!(
                "{}: {}",
                inner.state.as_str(),
                r.model.display_name
            )),
            None => HealthCheck::ok_with(inner.state.as_str()),
        }
    }

    // ------------------------------------------------------------------ audit

    async fn record(
        &self,
        event_type: &str,
        actor: &str,
        outcome: AuditOutcome,
        request_id: Option<Uuid>,
        details: JsonMap,
    ) {
        // Python kept only scalar values (str, int, float, bool, None).
        let details: JsonMap = details
            .into_iter()
            .filter(|(_, v)| !matches!(v, JsonValue::Array(_) | JsonValue::Object(_)))
            .collect();
        let event = AuditEvent::new(event_type, actor, outcome)
            .with_request(request_id)
            .with_details(details);
        if let Err(exc) = self.audit.record(event).await {
            log::error!(
                "audit.write_failed event={event_type} error={}",
                exc.message
            );
        }
    }

    async fn load_on_startup(&self, model_id: String) {
        if let Err(exc) = self.load(&model_id, None, SYSTEM_ACTOR, None).await {
            log::warn!(
                "model.startup_load_failed model_id={model_id} error={}",
                exc.message
            );
        }
    }
}

fn details<const N: usize>(pairs: [(&str, JsonValue); N]) -> JsonMap {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

/// Decrements the queue length when the waiting generation leaves the queue (or is dropped).
struct QueuedGuard {
    service: Weak<ModelService>,
}

impl Drop for QueuedGuard {
    fn drop(&mut self) {
        if let Some(svc) = self.service.upgrade() {
            if let Ok(mut inner) = svc.inner.lock() {
                inner.queued -= 1;
            }
        }
    }
}

/// Python's `finally` around a running generation: forget it, go back to READY, free the slot.
struct GenerationGuard {
    service: Weak<ModelService>,
    resident: Arc<Resident>,
    gen_id: Uuid,
    _permit: tokio::sync::OwnedSemaphorePermit,
    _task: TaskGuard,
}

impl Drop for GenerationGuard {
    fn drop(&mut self) {
        if let Ok(mut st) = self.resident.st.lock() {
            st.generations.shift_remove(&self.gen_id);
        }
        let Some(svc) = self.service.upgrade() else {
            return;
        };
        if let Ok(mut inner) = svc.inner.lock() {
            let idle = self
                .resident
                .st
                .lock()
                .map(|st| st.generations.is_empty())
                .unwrap_or(false);
            if same(&inner.resident, &self.resident)
                && inner.state == ModelState::Generating
                && idle
            {
                inner.state = ModelState::Ready;
            }
        }
        svc.changed();
    }
}

/// Cleans up a load whose future was dropped while the engine was loading.
struct LoadCleanup {
    service: Weak<ModelService>,
    resident: Arc<Resident>,
    actor: String,
    request_id: Option<Uuid>,
    armed: bool,
}

impl Drop for LoadCleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Some(svc) = self.service.upgrade() else {
            return;
        };
        svc.discard(&self.resident);
        {
            let mut inner = svc.inner();
            inner.state = ModelState::Failed;
            inner.last_error = Some("load cancelled".to_string());
        }
        svc.changed();
        if let Ok(runtime) = Handle::try_current() {
            let actor = self.actor.clone();
            let request_id = self.request_id;
            let model_id = self.resident.model.id.clone();
            runtime.spawn(async move {
                svc.record(
                    "model.load",
                    &actor,
                    AuditOutcome::Failure,
                    request_id,
                    details([
                        ("model_id", json!(model_id)),
                        ("error", json!("load cancelled")),
                    ]),
                )
                .await;
            });
        }
    }
}

#[async_trait]
impl Component for ModelService {
    fn name(&self) -> &str {
        "model_runtime"
    }

    async fn start(&self) -> LaiResult<()> {
        let source = self
            .engine_source
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(enabled) = source {
            self.set_engine_enabled_initial(enabled());
        }
        let Some(startup) = &self.startup_model else {
            return Ok(());
        };
        if self.inner().engine_off {
            log::info!("model.startup_load_skipped reason=engine_off");
            return Ok(());
        }
        if let Some(model_id) = startup() {
            if let Some(svc) = self.me.upgrade() {
                self.spawn(async move { svc.load_on_startup(model_id).await });
            }
        }
        Ok(())
    }

    async fn stop(&self) -> LaiResult<()> {
        let tasks: Vec<JoinHandle<()>> =
            std::mem::take(&mut *self.background.lock().unwrap_or_else(|e| e.into_inner()));
        for task in &tasks {
            task.abort();
        }
        for task in tasks {
            let _ = task.await;
        }
        let _transition = self.transition.lock().await;
        self.unload_locked(SYSTEM_ACTOR, "core stopping", None)
            .await
    }

    async fn check_health(&self) -> HealthCheck {
        self.check_health_now()
    }
}
