//! The engine host end to end: the real Rust host, the real Python worker (`lai_engines.worker`)
//! and the scripted fake engine (`LAI_ENGINES_FAKE=1`). Port of the host/worker parts of
//! `tests/integration/test_model_runtime.py` (load / stream / unload, crashes, cancellation).
//!
//! Needs a Python 3.12+ interpreter (`LAI_TEST_PYTHON`, default `python3`).

mod common;

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use lai_contracts::components::model_runtime::{
    ChatMessage, ChunkStream, EngineExit, EngineHost, EngineHostFactory, EngineLoadSpec,
    EngineOptions, FinishReason, GenerationChunk, GenerationRequest, LlamaCppOptions, MlxOptions,
    ModelEngine, ModelFormat,
};
use lai_contracts::errors::{ErrorCode, ErrorKind, LaiResult};
use lai_infra_models::{
    EngineHostConfig, FootprintFn, SubprocessEngineHost, SubprocessEngineHostFactory,
};
use serde_json::json;
use tempfile::TempDir;
use uuid::Uuid;

const LIMIT: Duration = Duration::from_secs(60);

fn engines_src() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../engines/src")
}

fn python() -> PathBuf {
    std::env::var_os("LAI_TEST_PYTHON")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("python3"))
}

struct Fixture {
    tmp: TempDir,
    exits: Arc<Mutex<Vec<EngineExit>>>,
    measured: Arc<Mutex<Vec<i64>>>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            tmp: TempDir::new().unwrap(),
            exits: Arc::default(),
            measured: Arc::default(),
        }
    }

    fn config(&self) -> EngineHostConfig {
        let mut env: HashMap<String, String> = std::env::vars().collect();
        env.insert(
            "PYTHONPATH".into(),
            engines_src().to_string_lossy().into_owned(),
        );
        env.insert("LAI_ENGINES_FAKE".into(), "1".into());
        let measured = Arc::clone(&self.measured);
        let footprint: FootprintFn = Arc::new(move |pid| {
            measured.lock().unwrap().push(pid);
            Some(123_456)
        });
        let mut config = EngineHostConfig::new(self.log_path(), 30.0, footprint);
        config.python = python();
        config.env = Some(env);
        config
    }

    fn log_path(&self) -> PathBuf {
        self.tmp.path().join("logs/engine.log")
    }

    fn host(&self) -> SubprocessEngineHost {
        self.host_with(self.config())
    }

    fn host_with(&self, config: EngineHostConfig) -> SubprocessEngineHost {
        let host = SubprocessEngineHost::new(config);
        let exits = Arc::clone(&self.exits);
        host.set_exit_handler(Box::new(move |exit| exits.lock().unwrap().push(exit)));
        host
    }

    fn model(&self, spec: serde_json::Value) -> String {
        let path = self
            .tmp
            .path()
            .join(format!("model-{}.json", Uuid::new_v4()));
        std::fs::write(&path, spec.to_string()).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn exits(&self) -> Vec<EngineExit> {
        self.exits.lock().unwrap().clone()
    }
}

fn load_spec(path: &str, context_length: i64) -> EngineLoadSpec {
    EngineLoadSpec {
        engine: ModelEngine::LlamaCpp,
        format: ModelFormat::Gguf,
        path: path.to_string(),
        context_length,
        memory_limit_bytes: 1 << 30,
        embedding: false,
        options: Default::default(),
    }
}

fn request(text: &str, max_tokens: i64) -> GenerationRequest {
    GenerationRequest {
        id: Uuid::new_v4(),
        messages: vec![ChatMessage::user(text)],
        temperature: 0.0,
        top_p: 1.0,
        top_k: 0,
        max_tokens,
        json_schema: None,
        pace_ms: 0,
        duty_percent: 100,
        state_dir: None,
    }
}

fn pid_alive(pid: i64) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn sigkill(pid: i64) {
    let status = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

async fn wait_until(mut predicate: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !predicate() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition not reached in time"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn collect(mut stream: ChunkStream) -> (String, LaiResult<GenerationChunk>) {
    let mut text = String::new();
    while let Some(item) = stream.next().await {
        match item {
            Ok(chunk) if chunk.finished => return (text, Ok(chunk)),
            Ok(chunk) => text.push_str(&chunk.text),
            Err(err) => return (text, Err(err)),
        }
    }
    panic!("stream ended without a final chunk")
}

async fn run<F: std::future::Future<Output = ()>>(test: F) {
    tokio::time::timeout(LIMIT, test)
        .await
        .expect("test timed out");
}

#[tokio::test]
async fn load_stream_count_and_unload() {
    run(async {
        let fx = Fixture::new();
        let host = fx.host();
        assert!(!host.alive() && host.pid().is_none() && host.resident_bytes().is_none());
        let model = fx.model(json!({"reply": "hello from the fake engine", "stdout_noise": true}));
        let info = host.load(load_spec(&model, 2048)).await.unwrap();
        let pid = info.pid;
        assert_eq!(host.pid(), Some(pid));
        assert!(host.alive() && pid != i64::from(std::process::id()) && pid_alive(pid));
        assert_eq!(info.context_length, 2048);
        assert!(info.constrains_json && info.load_seconds >= 0.0);
        assert_eq!(host.resident_bytes(), Some(123_456));
        assert_eq!(*fx.measured.lock().unwrap(), vec![pid]);

        let req = request("hello world", 24);
        let id = req.id;
        let (text, done) = collect(host.generate(req).await.unwrap()).await;
        let done = done.unwrap();
        assert_eq!(text, "hello from the fake engine");
        assert_eq!(done.id, id);
        assert_eq!(done.finish_reason, Some(FinishReason::Stop));
        assert_eq!(done.completion_tokens, Some(9));
        assert_eq!(done.prompt_tokens, Some(4 + 4 + 2)); // ceil(11/3) + template + generation prompt

        let limited = collect(host.generate(request("hi", 3)).await.unwrap())
            .await
            .1
            .unwrap();
        assert_eq!(limited.finish_reason, Some(FinishReason::Length));
        assert_eq!(limited.completion_tokens, Some(3));

        let tokens = host
            .count_tokens(vec![ChatMessage::system("abcdef"), ChatMessage::user("x")])
            .await
            .unwrap();
        assert_eq!(tokens, (2 + 4) + (1 + 4) + 2);
        assert_eq!(
            host.count_texts(vec!["abcd".into(), String::new(), "x".into()])
                .await
                .unwrap(),
            vec![2, 0, 1]
        );
        assert_eq!(host.count_texts(vec![]).await.unwrap(), Vec::<i64>::new());

        host.shutdown(10.0).await;
        assert!(!host.alive() && host.resident_bytes().is_none());
        wait_until(|| !pid_alive(pid)).await;
        let exits = fx.exits();
        assert_eq!(exits.len(), 1);
        assert_eq!(exits[0].pid, pid);
        assert!(exits[0].expected);
        assert_eq!(exits[0].detail, "unloaded");
        assert_eq!(exits[0].returncode, Some(0));

        // library prints went to the private engine log, never to the event pipe
        let log = std::fs::read_to_string(fx.log_path()).unwrap();
        assert!(log.contains("stdout noise"), "{log}");
        let mode = std::fs::metadata(fx.log_path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);

        let err = host.count_texts(vec!["a".into()]).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::ModelCrashed);
        assert_eq!(err.message, "the engine process is not running");
    })
    .await;
}

#[tokio::test]
async fn engine_options_reach_the_worker_and_bad_ones_are_refused() {
    run(async {
        let fx = Fixture::new();
        let log = fx.tmp.path().join("loads.jsonl");
        let model = fx.model(json!({"reply": "ok", "load_log": log.to_string_lossy()}));
        let options = EngineOptions {
            llama_cpp: LlamaCppOptions {
                gpu_layers: 20,
                batch_size: 256,
                threads: 6,
                flash_attention: true,
                use_mmap: false,
                min_p: 0.05,
                repeat_penalty: 1.15,
                seed: 7,
            },
            mlx: MlxOptions {
                cache_limit_mb: 128,
                min_p: 0.1,
                repetition_penalty: 1.3,
                seed: -1,
            },
        };
        for engine in [ModelEngine::LlamaCpp, ModelEngine::Mlx] {
            let host = fx.host();
            let spec = EngineLoadSpec {
                engine,
                options: options.clone(),
                ..load_spec(&model, 2048)
            };
            host.load(spec).await.unwrap();
            host.shutdown(10.0).await;
        }
        let lines: Vec<serde_json::Value> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        // Only the loaded engine's own options go to the worker.
        assert_eq!(
            lines,
            vec![
                json!({"engine": "llama_cpp", "options": {
                    "gpu_layers": 20, "batch_size": 256, "threads": 6, "flash_attention": true,
                    "use_mmap": false, "min_p": 0.05, "repeat_penalty": 1.15, "seed": 7}}),
                json!({"engine": "mlx", "options": {
                    "cache_limit_mb": 128, "min_p": 0.1, "repetition_penalty": 1.3, "seed": -1}}),
            ]
        );

        // Out-of-range options are refused before a worker starts.
        let host = fx.host();
        let mut bad = options.clone();
        bad.llama_cpp.gpu_layers = -5;
        let err = host
            .load(EngineLoadSpec {
                options: bad,
                ..load_spec(&model, 2048)
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ValidationFailed);
        assert!(!host.alive() && host.pid().is_none());
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2);
    })
    .await;
}

#[tokio::test]
async fn paced_generation_spaces_steps_and_follows_a_new_pace() {
    run(async {
        let fx = Fixture::new();
        let host = fx.host();
        let model = fx.model(json!({"reply": "abc", "never_stop": true}));
        host.load(load_spec(&model, 2048)).await.unwrap();
        let mut req = request("go", 12);
        req.pace_ms = 150;
        let id = req.id;
        let mut stream = host.generate(req).await.unwrap();
        let mut times = Vec::new();
        let done = loop {
            let chunk = stream.next().await.unwrap().unwrap();
            if chunk.finished {
                break chunk;
            }
            times.push(std::time::Instant::now());
            if times.len() == 2 {
                host.set_pace(id, 0, 100).await; // the pressure dropped
            }
        };
        assert_eq!(done.completion_tokens, Some(12));
        let gaps: Vec<Duration> = times.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(gaps[0] >= Duration::from_millis(130), "{gaps:?}");
        assert!(
            gaps[3..].iter().all(|g| *g < Duration::from_millis(100)),
            "{gaps:?}"
        );
        // A pause is capped by the host (MAX_TOKEN_PAUSE_MS) and a cancel ends it at once.
        let mut req = request("go", 50);
        req.pace_ms = 60_000;
        let id = req.id;
        let mut stream = host.generate(req).await.unwrap();
        assert!(!stream.next().await.unwrap().unwrap().finished);
        let started = std::time::Instant::now();
        host.cancel(id).await;
        let last = loop {
            let chunk = stream.next().await.unwrap().unwrap();
            if chunk.finished {
                break chunk;
            }
        };
        assert_eq!(last.finish_reason, Some(FinishReason::Cancelled));
        assert!(started.elapsed() < Duration::from_millis(900));
        host.set_pace(Uuid::new_v4(), 10, 100).await; // unknown generation: ignored
        host.shutdown(10.0).await;
    })
    .await;
}

#[tokio::test]
async fn load_failure_is_reported_and_the_worker_stops() {
    run(async {
        let fx = Fixture::new();
        let host = fx.host();
        let missing = fx.tmp.path().join("missing.json");
        let err = host
            .load(load_spec(missing.to_str().unwrap(), 2048))
            .await
            .unwrap_err();
        assert!(err.is(ErrorKind::ModelLoad));
        assert_eq!(err.message, "the engine could not load the model");
        let detail = err.details["error"].as_str().unwrap().to_string();
        assert!(detail.starts_with("FileNotFoundError"), "{detail}");
        assert!(!host.alive());
        let exits = fx.exits();
        assert_eq!(exits.len(), 1);
        assert!(exits[0].expected && exits[0].detail == "unloaded");

        // a host is single-use
        let again = host
            .load(load_spec(&fx.model(json!({})), 2048))
            .await
            .unwrap_err();
        assert!(again.is(ErrorKind::Conflict));
        assert_eq!(again.message, "this engine host has already been used");

        let host = fx.host();
        let err = host
            .load(load_spec(
                &fx.model(json!({"fail_load": "bad weights"})),
                2048,
            ))
            .await
            .unwrap_err();
        assert_eq!(err.details["error"], "RuntimeError: bad weights");
    })
    .await;
}

#[tokio::test]
async fn load_timeout_kills_the_worker() {
    run(async {
        let fx = Fixture::new();
        let mut config = fx.config();
        config.load_timeout = 0.5;
        let host = fx.host_with(config);
        let model = fx.model(json!({"load_delay": 30}));
        let err = host.load(load_spec(&model, 2048)).await.unwrap_err();
        assert!(err.is(ErrorKind::ModelLoad));
        assert_eq!(err.message, "loading the model timed out");
        assert_eq!(err.details["timeout_s"], 0.5);
        host.wait_exited().await;
        let exits = fx.exits();
        assert_eq!(exits.len(), 1);
        assert!(exits[0].expected);
        assert_eq!(exits[0].detail, "load timed out");
        assert_eq!(exits[0].returncode, Some(-9));
        assert!(!pid_alive(exits[0].pid));
    })
    .await;
}

#[tokio::test]
async fn abandoned_load_kills_the_worker() {
    run(async {
        let fx = Fixture::new();
        let host = fx.host();
        let model = fx.model(json!({"load_delay": 30}));
        let abandoned = tokio::time::timeout(
            Duration::from_millis(1500),
            host.load(load_spec(&model, 2048)),
        )
        .await;
        assert!(abandoned.is_err());
        host.wait_exited().await;
        let exits = fx.exits();
        assert_eq!(exits.len(), 1);
        assert!(exits[0].expected && exits[0].detail == "load aborted");
    })
    .await;
}

#[tokio::test]
async fn spawn_failure_is_a_load_error() {
    run(async {
        let fx = Fixture::new();
        let mut config = fx.config();
        config.python = fx.tmp.path().join("no-such-python");
        let host = fx.host_with(config);
        let err = host
            .load(load_spec(&fx.model(json!({})), 2048))
            .await
            .unwrap_err();
        assert!(err.is(ErrorKind::ModelLoad));
        assert_eq!(err.message, "the engine process could not be started");
        assert!(!host.alive() && fx.exits().is_empty());
    })
    .await;
}

#[tokio::test]
async fn crash_during_generation_fails_the_request_cleanly() {
    run(async {
        let fx = Fixture::new();
        let host = fx.host();
        let model = fx.model(json!({"reply": "abc", "never_stop": true, "token_delay": 0.005}));
        let info = host.load(load_spec(&model, 32768)).await.unwrap();
        let mut stream = host.generate(request("go", 30000)).await.unwrap();
        assert!(!stream.next().await.unwrap().unwrap().finished);
        sigkill(info.pid);
        let err = loop {
            match stream.next().await.expect("stream ended without an error") {
                Ok(chunk) => assert!(!chunk.finished),
                Err(err) => break err,
            }
        };
        assert_eq!(err.code, ErrorCode::ModelCrashed);
        assert!(err.retryable());
        assert_eq!(err.message, "the engine process exited during generation");
        assert!(stream.next().await.is_none());
        host.wait_exited().await;
        assert!(!host.alive());
        let exits = fx.exits();
        assert_eq!(exits.len(), 1);
        assert!(!exits[0].expected);
        assert_eq!(exits[0].returncode, Some(-9));
        assert_eq!(
            exits[0].detail,
            "engine process exited unexpectedly (returncode -9)"
        );
        // calls after the crash fail fast
        let err = host.generate(request("again", 4)).await.err().unwrap();
        assert_eq!(err.code, ErrorCode::ModelCrashed);
    })
    .await;
}

#[tokio::test]
async fn crash_while_idle_is_reported_through_the_exit_handler() {
    run(async {
        let fx = Fixture::new();
        let host = fx.host();
        let info = host
            .load(load_spec(&fx.model(json!({})), 2048))
            .await
            .unwrap();
        sigkill(info.pid);
        host.wait_exited().await;
        let exits = fx.exits();
        assert_eq!(exits.len(), 1);
        assert!(!exits[0].expected && exits[0].pid == info.pid);
        host.shutdown(1.0).await; // no-op once exited
        host.kill("late"); // no-op once exited
        assert_eq!(fx.exits().len(), 1);
    })
    .await;
}

#[tokio::test]
async fn cancel_by_id_keeps_the_partial_reply_and_the_engine_stays_usable() {
    run(async {
        let fx = Fixture::new();
        let host = fx.host();
        let model = fx.model(json!({"reply": "abc", "never_stop": true, "token_delay": 0.005}));
        host.load(load_spec(&model, 32768)).await.unwrap();
        let req = request("go", 30000);
        let id = req.id;
        let mut stream = host.generate(req).await.unwrap();
        for _ in 0..3 {
            assert!(!stream.next().await.unwrap().unwrap().finished);
        }
        // counting is answered while the generation runs
        assert_eq!(
            host.count_texts(vec!["abcdef".into()]).await.unwrap(),
            vec![2]
        );
        host.cancel(id).await;
        let (_, done) = collect(stream).await;
        let done = done.unwrap();
        assert_eq!(done.finish_reason, Some(FinishReason::Cancelled));
        let produced = done.completion_tokens.unwrap();
        assert!((3..30000).contains(&produced), "{produced}");

        let again = collect(host.generate(request("again", 5)).await.unwrap())
            .await
            .1
            .unwrap();
        assert_eq!(again.finish_reason, Some(FinishReason::Length));
        assert_eq!(again.completion_tokens, Some(5));
        host.shutdown(10.0).await;
    })
    .await;
}

#[tokio::test]
async fn dropping_the_stream_cancels_the_generation() {
    run(async {
        let fx = Fixture::new();
        let host = fx.host();
        let model = fx.model(json!({"reply": "abc", "never_stop": true, "token_delay": 0.005}));
        host.load(load_spec(&model, 32768)).await.unwrap();
        let mut stream = host.generate(request("go", 30000)).await.unwrap();
        assert!(!stream.next().await.unwrap().unwrap().finished);
        drop(stream); // client went away
                      // the next generation waits for the drain instead of finding the engine busy
        let next = collect(host.generate(request("next", 4)).await.unwrap())
            .await
            .1
            .unwrap();
        assert_eq!(next.completion_tokens, Some(4));
        host.shutdown(10.0).await;
        assert_eq!(fx.exits()[0].detail, "unloaded");
    })
    .await;
}

#[tokio::test]
async fn busy_engine_duplicate_ids_and_generation_errors() {
    run(async {
        let fx = Fixture::new();
        let host = fx.host();
        let model = fx.model(json!({"reply": "abc", "never_stop": true, "token_delay": 0.01}));
        host.load(load_spec(&model, 512)).await.unwrap();
        let first = request("go", 200);
        let mut stream = host.generate(first.clone()).await.unwrap();
        assert!(!stream.next().await.unwrap().unwrap().finished);

        let dup = host.generate(first.clone()).await.err().unwrap();
        assert!(dup.is(ErrorKind::Conflict));
        assert_eq!(dup.message, "duplicate generation id");

        let busy = collect(host.generate(request("second", 5)).await.unwrap())
            .await
            .1;
        let busy = busy.unwrap_err();
        assert!(busy.is(ErrorKind::Conflict));
        assert_eq!(busy.message, "engine busy");

        host.cancel(first.id).await;
        assert_eq!(
            collect(stream).await.1.unwrap().finish_reason,
            Some(FinishReason::Cancelled)
        );

        // the latest message alone does not fit the 512-token context
        let overflow = collect(host.generate(request(&"x".repeat(3000), 8)).await.unwrap())
            .await
            .1
            .unwrap_err();
        assert!(overflow.is(ErrorKind::ContextOverflow));
        assert_eq!(overflow.code, ErrorCode::ContextOverflow);
        assert!(
            overflow.message.contains("504-token context budget"),
            "{}",
            overflow.message
        );
        host.shutdown(10.0).await;

        let host = fx.host();
        host.load(load_spec(&fx.model(json!({"fail_generate": "boom"})), 512))
            .await
            .unwrap();
        let failed = collect(host.generate(request("hi", 5)).await.unwrap())
            .await
            .1
            .unwrap_err();
        assert!(failed.is(ErrorKind::Model));
        assert_eq!(failed.message, "the engine failed while generating");
        assert_eq!(failed.details["error"], "RuntimeError: boom");
        host.shutdown(10.0).await;
    })
    .await;
}

#[tokio::test]
async fn kill_reports_an_expected_exit_with_the_reason() {
    run(async {
        let fx = Fixture::new();
        let host = fx.host();
        let info = host
            .load(load_spec(&fx.model(json!({})), 2048))
            .await
            .unwrap();
        host.kill("memory cap exceeded");
        host.wait_exited().await;
        let exits = fx.exits();
        assert_eq!(exits.len(), 1);
        assert!(exits[0].expected);
        assert_eq!(exits[0].detail, "memory cap exceeded");
        assert!(!pid_alive(info.pid));
    })
    .await;
}

#[tokio::test]
async fn dropping_the_host_ends_the_worker() {
    run(async {
        let fx = Fixture::new();
        let factory = SubprocessEngineHostFactory::new(fx.config());
        let host = factory.create();
        let info = host
            .load(load_spec(&fx.model(json!({})), 2048))
            .await
            .unwrap();
        assert!(pid_alive(info.pid));
        drop(host); // like the core going away: the worker sees EOF on stdin and exits
        wait_until(|| !pid_alive(info.pid)).await;
    })
    .await;
}

// --------------------------------------------------------------------------- embedding mode

fn embed_spec(path: &str) -> EngineLoadSpec {
    EngineLoadSpec {
        embedding: true,
        ..load_spec(path, 512)
    }
}

fn cosine(a: &[f64], b: &[f64]) -> f64 {
    let dot: f64 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na = a.iter().map(|x| x * x).sum::<f64>().sqrt();
    let nb = b.iter().map(|x| x * x).sum::<f64>().sqrt();
    dot / (na * nb)
}

#[tokio::test]
async fn an_embedding_worker_returns_one_vector_per_text() {
    run(async {
        let fx = Fixture::new();
        let host = fx.host();
        let model = fx.model(json!({"embedding_dim": 24, "concepts": [["바다", "해변"]]}));
        let info = host.load(embed_spec(&model)).await.unwrap();
        assert_eq!(info.dimensions, Some(24));
        let vectors = host
            .embed(vec![
                "바다에 가고 싶다".into(),
                "해변을 걷고 싶어".into(),
                "주식 시장".into(),
            ])
            .await
            .unwrap();
        assert_eq!(vectors.len(), 3);
        assert!(vectors.iter().all(|v| v.len() == 24));
        assert!(cosine(&vectors[0], &vectors[1]) > cosine(&vectors[0], &vectors[2]));
        assert!(host.embed(Vec::new()).await.unwrap().is_empty());
        host.shutdown(5.0).await;
    })
    .await;
}

#[tokio::test]
async fn embed_failures_and_cancellation_are_reported() {
    run(async {
        let fx = Fixture::new();
        let host = fx.host();
        let broken = fx.model(json!({"fail_embed": "boom"}));
        host.load(embed_spec(&broken)).await.unwrap();
        let err = host.embed(vec!["x".into()]).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::ModelError);
        host.shutdown(5.0).await;

        // A slow batch abandoned midway is cancelled in the worker, which stays usable.
        let host = fx.host();
        let slow = fx.model(json!({"embed_delay": 0.2}));
        host.load(embed_spec(&slow)).await.unwrap();
        let texts: Vec<String> = (0..50).map(|i| format!("text {i}")).collect();
        let abandoned = tokio::time::timeout(Duration::from_millis(300), host.embed(texts)).await;
        assert!(abandoned.is_err());
        let started = tokio::time::Instant::now();
        let mut result = host.embed(vec!["after".into()]).await;
        // The cancel races the next command: retry once while the worker drains the old batch.
        if result.is_err() {
            tokio::time::sleep(Duration::from_millis(500)).await;
            result = host.embed(vec!["after".into()]).await;
        }
        assert_eq!(result.unwrap().len(), 1);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the batch was not cancelled"
        );
        host.shutdown(5.0).await;
    })
    .await;
}

/// The real llama.cpp engine in embedding mode on a tiny random GGUF (needs `llama_cpp` in the
/// interpreter: the repo's `.venv`; skipped when it is missing).
#[tokio::test]
async fn llama_cpp_embeds_with_a_tiny_real_gguf() {
    let venv = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.venv/bin/python");
    let has_llama = std::process::Command::new(&venv)
        .args(["-c", "import llama_cpp"])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !has_llama {
        eprintln!("skipped: no llama_cpp in {}", venv.display());
        return;
    }
    run(async {
        let fx = Fixture::new();
        let gguf = common::build_gguf_llama_random(&fx.tmp.path().join("tiny"));
        let mut config = fx.config();
        config.python = venv.clone();
        if let Some(env) = config.env.as_mut() {
            env.remove("LAI_ENGINES_FAKE");
        }
        let host = fx.host_with(config);
        let info = host
            .load(embed_spec(&gguf.to_string_lossy()))
            .await
            .unwrap();
        assert_eq!(info.dimensions, Some(64));
        assert_eq!(info.pooling.as_deref(), Some("mean"));
        let vectors = host
            .embed(vec!["안녕하세요".into(), "hello".into()])
            .await
            .unwrap();
        assert_eq!(vectors.len(), 2);
        assert!(vectors
            .iter()
            .all(|v| v.len() == 64 && v.iter().any(|x| *x != 0.0)));
        // Same text, same vector (deterministic, no state carried between texts).
        let again = host.embed(vec!["안녕하세요".into()]).await.unwrap();
        // The worker's measured footprint (reported in docs/PHASE8_5_REPORT.md).
        eprintln!(
            "embedding worker resident bytes (tiny GGUF): {:?}",
            host.resident_bytes()
        );
        assert!(cosine(&again[0], &vectors[0]) > 0.9999);
        host.shutdown(5.0).await;
    })
    .await;
}

/// Open descriptor numbers of `pid` (Linux `/proc`, macOS `lsof`).
fn fds_of(pid: i64) -> Vec<i64> {
    if cfg!(target_os = "linux") {
        return std::fs::read_dir(format!("/proc/{pid}/fd"))
            .map(|d| {
                d.flatten()
                    .filter_map(|e| e.file_name().to_str()?.parse().ok())
                    .collect()
            })
            .unwrap_or_default();
    }
    let out = std::process::Command::new("lsof")
        .args(["-a", "-p", &pid.to_string(), "-d", "0-65535", "-F", "f"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.strip_prefix('f')?.parse().ok())
        .collect()
}

#[tokio::test]
async fn the_worker_inherits_no_stray_descriptor() {
    run(async {
        // A descriptor an ancestor left open without close-on-exec (a terminal, launchd, a CI
        // runner); `F_DUPFD` (not `F_DUPFD_CLOEXEC`) keeps it inheritable. Numbered high so the
        // worker's own files never take the same number.
        // SAFETY: duplicating our own stderr; closed again below.
        let stray = unsafe { libc::fcntl(2, libc::F_DUPFD, 300) };
        assert!(stray >= 300, "fcntl gave {stray}");
        let fx = Fixture::new();
        let host = fx.host();
        let model = fx.model(json!({"reply": "hi"}));
        let info = host.load(load_spec(&model, 512)).await.unwrap();
        // SAFETY: closing the descriptor duplicated above.
        unsafe { libc::close(stray) };
        let fds = fds_of(info.pid);
        assert!(!fds.is_empty(), "could not list the worker's descriptors");
        assert!(
            !fds.contains(&i64::from(stray)),
            "worker inherited fd {stray}: {fds:?}"
        );
        host.shutdown(5.0).await;
    })
    .await;
}
