//! Port of the ModelService parts of tests/integration/test_model_runtime.py, against a scripted
//! fake engine host instead of real MLX / llama.cpp worker processes.
//!
//! Not ported (they need real engines, IPC, the chat service or the database): discovery of real
//! model files, the chat / history round trip, `request.cancel` over IPC, persistence across UI
//! disconnects, custom-path approval, memory stats and the small-context chat test. The 15 GB
//! config check lives in the config crate.

mod common;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use lai_application::llm::RuntimeLanguageModel;
use lai_application::memory::ModelMemoryGovernor;
use lai_application::model_service::ModelService;
use lai_application::settings_service::SettingsService;
use lai_application::tasks::TaskRegistry;
use lai_contracts::components::governor::InferencePacing;
use lai_contracts::components::llm::{CompleteOptions, LanguageModel};
use lai_contracts::components::model_runtime::{
    ChatMessage, ChunkStream, FinishReason, InferenceParams, ModelState, SamplingOverrides,
    MODEL_MEMORY_HARD_CAP_BYTES,
};
use lai_contracts::config::ModelsConfig;
use lai_contracts::errors::{ErrorCode, ErrorKind, LaiResult};
use lai_contracts::lifecycle::Component;
use lai_contracts::tasks::TaskKind;
use lai_contracts::{json_map, JsonValue};

use common::*;

struct Rig {
    svc: Arc<ModelService>,
    world: Arc<World>,
    audit: Arc<MemAudit>,
    catalog: Arc<FakeCatalog>,
    governor: Arc<ModelMemoryGovernor>,
    tasks: TaskRegistry,
}

fn config() -> ModelsConfig {
    ModelsConfig {
        auto_restart_on_crash: true,
        ..ModelsConfig::default()
    }
}

fn rig_with(
    config: ModelsConfig,
    budget: Arc<dyn Fn() -> i64 + Send + Sync>,
    params: Arc<dyn Fn() -> InferenceParams + Send + Sync>,
    startup: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
) -> Rig {
    let world = World::new();
    let audit = Arc::new(MemAudit::default());
    let catalog = FakeCatalog::new(vec![
        model("tiny-mlx", 10_000_000),
        model("tiny.gguf", 12_000_000),
        model("endless-mlx", 10_000_000),
        model("endless.gguf", 12_000_000),
        model("broken.gguf", 6_000_000),
        model("huge.gguf", 16 * GB),
        model("big.gguf", 14 * GB),
    ]);
    world
        .broken_paths
        .lock()
        .unwrap()
        .insert("/models/broken.gguf".into());
    let governor = Arc::new(ModelMemoryGovernor::new(budget, Arc::new(FakeProbe)));
    let tasks = TaskRegistry::new();
    let svc = ModelService::new(
        catalog.clone(),
        Arc::new(FakeFactory(world.clone())),
        governor.clone(),
        tasks.clone(),
        audit.clone(),
        config,
        params,
        startup,
    );
    Rig {
        svc,
        world,
        audit,
        catalog,
        governor,
        tasks,
    }
}

fn rig() -> Rig {
    rig_with(
        config(),
        Arc::new(|| MODEL_MEMORY_HARD_CAP_BYTES),
        Arc::new(small_params),
        None,
    )
}

fn id(name: &str) -> String {
    model(name, 0).id
}

impl Rig {
    async fn load(&self, name: &str, params: InferenceParams) -> LaiResult<i64> {
        let status = self
            .svc
            .load(&id(name), Some(params), "pytest", None)
            .await?;
        Ok(status.worker_pid.expect("a loaded model has a worker"))
    }

    async fn generate(&self, text: &str, max_tokens: Option<i64>) -> LaiResult<ChunkStream> {
        self.svc
            .generate(
                vec![ChatMessage::user(text)],
                Some(SamplingOverrides {
                    max_tokens,
                    ..SamplingOverrides::default()
                }),
                "chat",
                None,
                "Generating reply",
                None,
            )
            .await
    }

    fn state(&self) -> ModelState {
        self.svc.status().state
    }
}

/// Drain a stream: (text, final chunk's reason, completion tokens) or the error.
async fn drain(mut stream: ChunkStream) -> LaiResult<(String, FinishReason, i64)> {
    let mut text = String::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if chunk.finished {
            return Ok((
                text,
                chunk.finish_reason.unwrap(),
                chunk.completion_tokens.unwrap(),
            ));
        }
        text.push_str(&chunk.text);
    }
    panic!("the stream ended without a final chunk");
}

// --------------------------------------------------------------------------- load / unload

#[tokio::test]
async fn load_generate_and_unload() {
    let r = rig();
    let pid = r.load("tiny.gguf", small_params()).await.unwrap();
    let status = r.svc.status();
    assert_eq!(status.state, ModelState::Ready);
    assert_eq!(status.model.as_ref().unwrap().id, id("tiny.gguf"));
    let estimate = status.estimate.clone().unwrap();
    assert!(estimate.fits && estimate.total_bytes <= 15 * GB);
    assert!(r.world.host_with_pid(pid).is_alive());

    let (text, reason, tokens) = drain(r.generate("hello world", Some(24)).await.unwrap())
        .await
        .unwrap();
    assert!(!text.is_empty());
    assert_eq!(reason, FinishReason::Stop);
    assert!(0 < tokens && tokens <= 24);
    assert_eq!(r.state(), ModelState::Ready);

    // The governor holds exactly the estimate, and the monitor's measurement shows in snapshots.
    let snap = r.governor.snapshot().await;
    assert_eq!(snap.reserved_bytes, estimate.total_bytes);
    assert!(snap.measured_model_bytes.unwrap() > 0);

    let unloaded = r.svc.unload("pytest", None).await.unwrap();
    assert_eq!(unloaded.state, ModelState::Unloaded);
    assert!(!r.world.host_with_pid(pid).is_alive());
    assert_eq!(r.governor.reserved_bytes(), 0);
    let types = r.audit.types();
    assert!(types.contains(&"model.load".into()) && types.contains(&"model.unload".into()));
    assert!(r.tasks.list().is_empty());
}

#[tokio::test]
async fn generation_without_model_is_refused() {
    let r = rig();
    let err = r.generate("hi", None).await.err().unwrap();
    assert_eq!(err.code, ErrorCode::ModelNotLoaded);
}

#[tokio::test]
async fn language_model_adapter_completes_over_the_runtime() {
    let r = rig();
    let llm = RuntimeLanguageModel::new(r.svc.clone());
    assert_eq!(llm.model_id(), None);
    assert_eq!(llm.reserve_tokens(), 1024);
    r.load("tiny-mlx", small_params()).await.unwrap();
    assert_eq!(llm.model_id(), Some(id("tiny-mlx")));
    assert_eq!(llm.context_length(), Some(2048));
    assert_eq!(llm.reserve_tokens(), 64);
    let done = llm
        .complete(
            vec![ChatMessage::user("hello")],
            CompleteOptions {
                actor: "agent".into(),
                title: "Thinking".into(),
                json_schema: None,
                max_tokens: Some(3),
                temperature: None,
                ..CompleteOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(done.text, "t0 t1 t2 ");
    assert_eq!(done.finish_reason, "length");
    assert_eq!(done.completion_tokens, 3);
    assert_eq!(llm.count_texts(vec!["abc".into()]).await.unwrap(), [3]);
}

// --------------------------------------------------------------------------- switching

#[tokio::test]
async fn second_load_conflicts_and_switch_replaces_engine() {
    let r = rig();
    let first = r.load("tiny-mlx", small_params()).await.unwrap();
    let err = r.load("tiny.gguf", small_params()).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict); // never two models resident at once

    let switched = r
        .svc
        .switch(&id("tiny.gguf"), Some(small_params()), "pytest", None)
        .await
        .unwrap();
    assert_eq!(switched.state, ModelState::Ready);
    assert_eq!(switched.model.unwrap().id, id("tiny.gguf"));
    assert_ne!(switched.worker_pid, Some(first));
    assert!(!r.world.host_with_pid(first).is_alive());
    assert_eq!(r.world.alive_hosts(), 1);
    drain(r.generate("hello", Some(8)).await.unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn loading_the_same_model_again_is_a_no_op() {
    let r = rig();
    let first = r.load("tiny-mlx", small_params()).await.unwrap();
    assert_eq!(r.load("tiny-mlx", small_params()).await.unwrap(), first);
}

#[tokio::test]
async fn failed_switch_rolls_back_to_previous_model() {
    let r = rig();
    r.load("tiny-mlx", small_params()).await.unwrap();
    let err = r
        .svc
        .switch(&id("broken.gguf"), Some(small_params()), "pytest", None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ModelLoadFailed);
    assert_eq!(err.details["rolled_back"], true);
    assert_eq!(err.details["previous_model_id"], id("tiny-mlx").as_str());
    let status = r.svc.status();
    assert_eq!(status.state, ModelState::Ready);
    assert_eq!(status.model.unwrap().id, id("tiny-mlx"));
    drain(r.generate("hi", Some(4)).await.unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn concurrent_transitions_are_serialized() {
    let r = rig();
    r.world.load_delay_ms.store(100, Ordering::SeqCst);
    let (a, b) = tokio::join!(
        r.load("tiny-mlx", small_params()),
        r.load("tiny.gguf", small_params())
    );
    let errors: Vec<_> = [a, b].into_iter().filter_map(Result::err).collect();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].code, ErrorCode::Conflict);
    let status = r.svc.status();
    // Only one model reserved.
    assert_eq!(
        r.governor.reserved_bytes(),
        status.estimate.unwrap().total_bytes
    );
}

// --------------------------------------------------------------------------- 15 GB cap

#[tokio::test]
async fn model_over_15gb_is_refused_before_any_engine_starts() {
    let r = rig();
    let estimate = r
        .svc
        .estimate(&id("huge.gguf"), Some(small_params()))
        .await
        .unwrap();
    assert!(estimate.total_bytes > 15 * GB && !estimate.fits);
    let err = r.load("huge.gguf", small_params()).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::MemoryCapExceeded);
    assert_eq!(err.details["budget_bytes"], 15 * GB);
    let status = r.svc.status();
    assert_eq!(status.state, ModelState::Unloaded);
    assert_eq!(status.worker_pid, None);
    assert_eq!(r.governor.reserved_bytes(), 0);
    assert!(r.world.hosts.lock().unwrap().is_empty()); // no engine was ever created
    let denied = r.audit.of_type("model.load");
    assert_eq!(denied.len(), 1);
    assert_eq!(denied[0].details["reason"], "memory_cap");
}

#[tokio::test]
async fn cap_counts_kv_cache_and_overhead_not_just_weights() {
    // 14 GB of weights fits alone; the KV cache + overhead pushes it over.
    let r = rig();
    let estimate = r
        .svc
        .estimate(&id("big.gguf"), Some(small_params()))
        .await
        .unwrap();
    assert_eq!(estimate.weights_bytes, 14 * GB);
    assert!(estimate.weights_bytes < 15 * GB && 15 * GB < estimate.total_bytes);
    let err = r.load("big.gguf", small_params()).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::MemoryCapExceeded);
}

#[tokio::test]
async fn switch_to_oversized_model_keeps_current_model() {
    let r = rig();
    let first = r.load("tiny-mlx", small_params()).await.unwrap();
    let err = r
        .svc
        .switch(&id("huge.gguf"), Some(small_params()), "pytest", None)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::MemoryCapExceeded);
    let status = r.svc.status();
    assert_eq!(status.model.unwrap().id, id("tiny-mlx"));
    assert_eq!(status.worker_pid, Some(first)); // never unloaded
}

#[tokio::test]
async fn budget_can_be_lowered_but_never_raised_above_15gb() {
    let settings = Arc::new(SettingsService::new(Arc::new(MemSettings::new()), 15 * GB));
    settings.start().await.unwrap();
    let budget = {
        let settings = settings.clone();
        Arc::new(move || settings.model_budget_bytes())
    };
    let r = rig_with(config(), budget, Arc::new(small_params), None);
    let governor = r.governor.clone();
    settings.set_reserved_source(Arc::new(move || governor.reserved_bytes()));

    let too_big = json_map! {"resources.model_memory_budget_bytes" => 15 * GB + 1};
    let err = settings.update(too_big, "pytest").await.unwrap_err();
    assert_eq!(err.code, ErrorCode::ValidationFailed);
    let four = json_map! {"resources.model_memory_budget_bytes" => 4 * GB};
    settings.update(four, "pytest").await.unwrap();
    assert_eq!(r.governor.snapshot().await.budget_bytes, 4 * GB);

    r.catalog.add(model("padded.gguf", 2 * GB));
    r.load("padded.gguf", small_params()).await.unwrap();
    assert!(r.svc.status().estimate.unwrap().total_bytes > 2 * GB);
    // Cannot drop the budget below what is reserved.
    let two = json_map! {"resources.model_memory_budget_bytes" => 2 * GB};
    let err = settings.update(two, "pytest").await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    assert_eq!(r.governor.snapshot().await.budget_bytes, 4 * GB);
}

fn tight_config() -> ModelsConfig {
    ModelsConfig {
        engine_overhead_bytes: 0,
        overhead_fraction: 0.0,
        memory_sample_interval_ms: 20,
        ..config()
    }
}

const TIGHT_BUDGET: i64 = 256 * 1024 * 1024;

fn wide_params() -> InferenceParams {
    InferenceParams {
        context_length: 256,
        max_tokens: 64,
        ..small_params()
    }
}

#[tokio::test]
async fn measured_memory_over_budget_kills_the_engine_after_load() {
    // The estimate fits a 256 MiB budget, the real process does not: the monitor stops it.
    let r = rig_with(
        tight_config(),
        Arc::new(|| TIGHT_BUDGET),
        Arc::new(small_params),
        None,
    );
    assert!(
        r.svc
            .estimate(&id("tiny-mlx"), Some(wide_params()))
            .await
            .unwrap()
            .fits
    );
    let pid = r.load("tiny-mlx", wide_params()).await.unwrap();
    r.world.resident_bytes.store(GB, Ordering::SeqCst);
    wait_for(|| async { r.state() == ModelState::Failed }).await;
    let status = r.svc.status();
    assert_eq!(status.worker_pid, None);
    assert!(status.last_error.unwrap().contains("exceeded the"));
    assert!(!r.world.host_with_pid(pid).is_alive());
    wait_for(|| async { r.audit.types().contains(&"model.memory_cap_kill".into()) }).await;
    assert!(r.audit.types().contains(&"model.crash".into()));
    assert_eq!(r.governor.reserved_bytes(), 0);
    // A cap kill is never restarted.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(r.state(), ModelState::Failed);
}

#[tokio::test]
async fn measured_memory_over_budget_while_loading_fails_the_load() {
    let r = rig_with(
        tight_config(),
        Arc::new(|| TIGHT_BUDGET),
        Arc::new(small_params),
        None,
    );
    r.world.resident_bytes.store(GB, Ordering::SeqCst);
    r.world.load_delay_ms.store(200, Ordering::SeqCst);
    let err = r.load("tiny-mlx", wide_params()).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::MemoryCapExceeded);
    let status = r.svc.status();
    assert!(matches!(
        status.state,
        ModelState::Failed | ModelState::Unloaded
    ));
    assert_eq!(status.worker_pid, None);
    wait_for(|| async { r.audit.types().contains(&"model.memory_cap_kill".into()) }).await;
    assert_eq!(r.governor.reserved_bytes(), 0);
}

// --------------------------------------------------------------------------- crashes

#[tokio::test]
async fn engine_crash_is_reported_and_restarted() {
    let r = rig();
    let pid = r.load("tiny.gguf", small_params()).await.unwrap();
    r.world.host_with_pid(pid).crash();
    wait_for(|| async {
        let s = r.svc.status();
        s.state == ModelState::Ready && s.worker_pid.is_some_and(|p| p != pid)
    })
    .await;
    let after = r.svc.status();
    assert_eq!(after.crash_count, 1);
    assert_eq!(after.model.unwrap().id, id("tiny.gguf"));
    assert!(r.audit.types().contains(&"model.crash".into()));
    let (_, _, tokens) = drain(r.generate("still there?", Some(4)).await.unwrap())
        .await
        .unwrap();
    assert!(tokens > 0);
}

#[tokio::test]
async fn crash_during_generation_fails_the_request_cleanly() {
    let r = rig_with(
        ModelsConfig {
            auto_restart_on_crash: false,
            ..ModelsConfig::default()
        },
        Arc::new(|| MODEL_MEMORY_HARD_CAP_BYTES),
        Arc::new(small_params),
        None,
    );
    let pid = r.load("endless.gguf", endless_params()).await.unwrap();
    let mut stream = r.generate("go", Some(30_000)).await.unwrap();
    stream.next().await.unwrap().unwrap();
    r.world.host_with_pid(pid).crash();
    let err = loop {
        match stream.next().await.unwrap() {
            Ok(chunk) => assert!(!chunk.finished),
            Err(err) => break err,
        }
    };
    assert_eq!(err.code, ErrorCode::ModelCrashed);
    assert!(err.retryable());
    drop(stream);
    wait_for(|| async { r.state() == ModelState::Crashed }).await;
    assert_eq!(
        r.svc.status().last_error.unwrap(),
        "engine process exited unexpectedly (returncode -9)"
    );
}

// --------------------------------------------------------------------------- cancellation & tasks

#[tokio::test]
async fn cancel_generation_from_the_dashboard() {
    for name in ["endless-mlx", "endless.gguf"] {
        let r = rig();
        r.load(name, endless_params()).await.unwrap();
        let mut stream = r.generate("go", Some(30_000)).await.unwrap();
        stream.next().await.unwrap().unwrap();
        let running: Vec<_> = r
            .tasks
            .list()
            .into_iter()
            .filter(|t| t.kind == TaskKind::Generation)
            .collect();
        assert_eq!(running.len(), 1);
        assert!(running[0].cancellable);
        assert_eq!(running[0].client_name.as_deref(), Some("chat"));
        assert_eq!(r.state(), ModelState::Generating);
        assert!(r.tasks.cancel(running[0].id).await);
        let (_, reason, tokens) = drain(stream).await.unwrap();
        assert_eq!(reason, FinishReason::Cancelled);
        assert!(0 < tokens && tokens < 30_000);
        assert!(r.tasks.list().is_empty());
        assert_eq!(r.state(), ModelState::Ready);
        // The engine is idle and usable again.
        let (_, again, _) = drain(r.generate("again", Some(5)).await.unwrap())
            .await
            .unwrap();
        assert_eq!(again, FinishReason::Length);
    }
}

#[tokio::test]
async fn a_generation_cancelled_while_pacing_stops_at_once() {
    let r = rig();
    r.load("tiny.gguf", small_params()).await.unwrap();
    let pacing: lai_application::model_service::PacingSource = Arc::new(|| InferencePacing {
        delay_ms: 5_000,
        ..InferencePacing::NONE
    });
    r.svc.set_pacing(pacing.clone(), pacing);
    let svc = r.svc.clone();
    let started = std::time::Instant::now();
    let waiting = tokio::spawn(async move {
        svc.generate(
            vec![ChatMessage::user("hello")],
            Some(SamplingOverrides {
                max_tokens: Some(16),
                ..SamplingOverrides::default()
            }),
            "chat",
            None,
            "Generating reply",
            None,
        )
        .await
    });
    // The generation is queued and waiting out the pacing delay.
    wait_for(|| async {
        r.tasks
            .list()
            .iter()
            .any(|t| t.kind == TaskKind::Generation)
    })
    .await;
    let task = r.tasks.list()[0].clone();
    assert!(r.tasks.cancel(task.id).await);
    let stream = waiting.await.unwrap().unwrap();
    let (text, reason, _) = drain(stream).await.unwrap();
    assert_eq!((text.as_str(), reason), ("", FinishReason::Cancelled));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the cancel did not wait out the 5 s pacing delay"
    );
    assert!(r.world.requests.lock().unwrap().is_empty());
    assert_eq!(r.state(), ModelState::Ready);
    assert!(r.tasks.list().is_empty());
}

#[tokio::test]
async fn dropping_the_stream_frees_the_generation_slot() {
    let r = rig();
    r.load("endless-mlx", endless_params()).await.unwrap();
    let mut stream = r.generate("go", Some(30_000)).await.unwrap();
    stream.next().await.unwrap().unwrap();
    assert_eq!(r.svc.status().active_generations, 1);
    drop(stream);
    assert_eq!(r.state(), ModelState::Ready);
    assert_eq!(r.svc.status().active_generations, 0);
    assert!(r.tasks.list().is_empty());
}

#[tokio::test]
async fn loading_task_can_be_cancelled() {
    let r = rig();
    r.world.load_delay_ms.store(5_000, Ordering::SeqCst);
    let svc = r.svc.clone();
    let load = tokio::spawn(async move {
        svc.load(&id("tiny-mlx"), Some(small_params()), "pytest", None)
            .await
    });
    wait_for(|| async { r.tasks.list().iter().any(|t| t.kind == TaskKind::ModelLoad) }).await;
    let task = r.tasks.list()[0].clone();
    assert!(r.tasks.cancel(task.id).await);
    let err = load.await.unwrap().unwrap_err();
    assert!(err.is(ErrorKind::RequestCancelled));
    assert_eq!(r.state(), ModelState::Failed);
    assert_eq!(r.governor.reserved_bytes(), 0);
    assert_eq!(r.world.alive_hosts(), 0);
}

// --------------------------------------------------------------------------- sleep / wake

#[tokio::test]
async fn sleep_cancels_generation_and_refuses_work_until_wake() {
    let r = rig();
    let pid = r.load("endless-mlx", endless_params()).await.unwrap();
    let mut stream = r.generate("go", Some(30_000)).await.unwrap();
    stream.next().await.unwrap().unwrap();
    assert_eq!(r.svc.suspend().await, 1);
    assert!(r.svc.suspended());
    let (_, reason, _) = drain(stream).await.unwrap();
    assert_eq!(reason, FinishReason::Cancelled);

    let err = r.generate("while asleep", None).await.err().unwrap();
    assert_eq!(err.code, ErrorCode::Suspended);
    assert!(err.retryable());

    let health = r.svc.resume().await;
    assert!(health.healthy);
    assert!(!r.svc.suspended());
    assert_eq!(r.state(), ModelState::Ready);
    assert_eq!(r.svc.status().worker_pid, Some(pid)); // the model stayed loaded across sleep
    let (_, _, tokens) = drain(r.generate("awake", Some(3)).await.unwrap())
        .await
        .unwrap();
    assert_eq!(tokens, 3);
    let types = r.audit.types();
    assert!(types.contains(&"system.sleep".into()) && types.contains(&"system.wake".into()));
}

#[tokio::test]
async fn wake_detects_engine_that_died_during_sleep() {
    let r = rig();
    let pid = r.load("tiny.gguf", small_params()).await.unwrap();
    r.svc.suspend().await;
    r.world.host_with_pid(pid).die_silently();
    let health = r.svc.resume().await;
    assert!(!health.healthy);
    wait_for(|| async {
        let s = r.svc.status();
        s.state == ModelState::Ready && s.worker_pid.is_some_and(|p| p != pid)
    })
    .await;
}

// --------------------------------------------------------------------------- lifecycle

#[tokio::test]
async fn core_stop_shuts_the_engine_down() {
    let r = rig();
    let pid = r.load("tiny.gguf", small_params()).await.unwrap();
    r.svc.stop().await.unwrap();
    assert!(!r.world.host_with_pid(pid).is_alive());
    assert_eq!(r.state(), ModelState::Unloaded);
    let unload = r.audit.of_type("model.unload");
    assert_eq!(unload[0].details["reason"], "core stopping");
}

#[tokio::test]
async fn startup_model_is_loaded_by_the_core_itself() {
    let params = InferenceParams {
        context_length: 2048,
        max_tokens: 64,
        ..InferenceParams::default()
    };
    let r = rig_with(
        config(),
        Arc::new(|| MODEL_MEMORY_HARD_CAP_BYTES),
        Arc::new(move || params.clone()),
        Some(Arc::new(|| Some(id("tiny-mlx")))),
    );
    r.svc.start().await.unwrap();
    wait_for(|| async { r.state() == ModelState::Ready }).await;
    let status = r.svc.status();
    assert_eq!(status.model.unwrap().id, id("tiny-mlx"));
    assert_eq!(status.params.unwrap().context_length, 2048);
    assert_eq!(r.audit.of_type("model.load")[0].actor, "core");
    r.svc.stop().await.unwrap();
}

#[tokio::test]
async fn status_listeners_see_every_transition() {
    let r = rig();
    let seen: Arc<Mutex<Vec<ModelState>>> = Arc::default();
    let sink = seen.clone();
    r.svc
        .add_listener(Arc::new(move |s| sink.lock().unwrap().push(s.state)));
    r.load("tiny-mlx", small_params()).await.unwrap();
    r.svc.unload("pytest", None).await.unwrap();
    let states = seen.lock().unwrap().clone();
    for expected in [
        ModelState::Loading,
        ModelState::Ready,
        ModelState::Unloading,
        ModelState::Unloaded,
    ] {
        assert!(
            states.contains(&expected),
            "{expected} missing from {states:?}"
        );
    }
}

#[tokio::test]
async fn load_audit_records_scalar_details() {
    let r = rig();
    r.load("tiny-mlx", small_params()).await.unwrap();
    let load = &r.audit.of_type("model.load")[0];
    assert_eq!(load.actor, "pytest");
    assert_eq!(load.details["load_seconds"], JsonValue::from(0.012));
    assert_eq!(load.details["engine"], "mlx");
    assert_eq!(load.details["context_length"], 2048);
}
