//! Model runtime end to end (port of Python `tests/integration/test_model_runtime.py`): the real
//! core, real IPC, real engine worker processes. The worker runs the scripted fake engine instead
//! of MLX / llama.cpp; the model files are tiny but real (discovery and the estimator read them).
//! The 15 GB cap tests use sparse GGUF files whose size on disk is 14-16 GB.
//!
//! Needs a Python 3.12+ interpreter (`LAI_TEST_PYTHON`, default `python3`).

mod common;

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::Notify;

use common::*;
use lai_contracts::ipc::ServerMessage;
use lai_core::app::CoreApplication;
use lai_infra_ipc::client::EventHandler;
use lai_infra_ipc::ClientError;

/// An event handler that wakes `notify` on the first event.
fn first_event() -> (Arc<Notify>, EventHandler) {
    let notify = Arc::new(Notify::new());
    let n = notify.clone();
    (notify, Arc::new(move |_| n.notify_one()))
}

/// `chat.send` in the background; returns once its first delta arrived.
async fn streaming_chat(
    client: &Arc<lai_infra_ipc::IpcClient>,
) -> tokio::task::JoinHandle<Result<Value, ClientError>> {
    let (first, handler) = first_event();
    let c = client.clone();
    let task = tokio::spawn(async move {
        rpc_with(
            &c,
            "chat.send",
            json!({"text": "go", "overrides": {"max_tokens": 30000}}),
            Some(120_000),
            Some(handler),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(30), first.notified())
        .await
        .expect("first delta");
    task
}

fn endless_params() -> Value {
    params_with(json!({"context_length": 32768, "max_tokens": 30000}))
}

async fn with_endless(tmp: &std::path::Path, overrides: Value) -> Arc<CoreApplication> {
    let app = factory(tmp, overrides).await;
    let dir = app.settings.models_dir();
    gguf_model(&dir.join("endless.gguf"), endless());
    mlx_model(&dir.join("endless-mlx"), endless());
    app
}

// --------------------------------------------------------------------------- discovery & status

#[tokio::test(flavor = "multi_thread")]
async fn discovery_lists_real_models_and_catalog_targets() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    let client = connect(&app, "pytest").await;
    let listing = ok(&client, "model.list", json!({})).await;
    let mlx = model_by_name(&listing, "tiny-mlx");
    let gguf = model_by_name(&listing, "tiny.gguf");
    assert_eq!(
        (&mlx["engine"], &mlx["format"], &mlx["available"]),
        (&json!("mlx"), &json!("mlx"), &json!(true))
    );
    assert_eq!(
        (&gguf["engine"], &gguf["format"], &gguf["available"]),
        (&json!("llama_cpp"), &json!("gguf"), &json!(true))
    );
    assert_eq!(
        gguf["architecture"]["layers"],
        tiny::TinyDims::default().layers
    );
    let catalog: Vec<&Value> = listing["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["source"] == "catalog")
        .collect();
    let mut families: Vec<&str> = catalog
        .iter()
        .map(|m| m["family"].as_str().unwrap())
        .collect();
    families.sort();
    assert_eq!(families, ["gemma-4-12b", "qwen3.5-9b"]); // shown, not present, nothing downloaded
    assert!(catalog.iter().all(|m| m["available"] == false));
    assert_eq!(listing["hard_cap_bytes"], 15 * GB);
    assert_eq!(listing["status"]["state"], "unloaded");
    client.close().await;
    app.stop().await.unwrap();
}

// --------------------------------------------------------------------------- load / chat / unload

#[tokio::test(flavor = "multi_thread")]
async fn load_stream_chat_and_unload() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    let client = connect(&app, "pytest").await;
    for (suffix, engine) in [("tiny-mlx", "mlx"), ("tiny.gguf", "llama_cpp")] {
        let (model, status) = load(&client, suffix, None).await;
        assert_eq!(status["state"], "ready");
        assert_eq!(status["model"]["engine"], engine);
        let pid = status["worker_pid"].as_i64().unwrap();
        assert!(pid != std::process::id() as i64 && pid_alive(pid));
        assert_eq!(status["estimate"]["fits"], true);
        assert!(status["estimate"]["total_bytes"].as_i64().unwrap() <= 15 * GB);

        let (events, handler) = recorder();
        let reply = rpc_with(
            &client,
            "chat.send",
            json!({"text": "hello world", "overrides": {"max_tokens": 24}}),
            Some(120_000),
            Some(handler),
        )
        .await
        .unwrap();
        let deltas: Vec<String> = events
            .lock()
            .unwrap()
            .iter()
            .map(|e| {
                assert_eq!(e["type"], "chat.delta");
                e["payload"]["text"].as_str().unwrap().to_string()
            })
            .collect();
        assert_eq!(reply["model_id"], model["id"]);
        assert!(!deltas.is_empty());
        assert_eq!(reply["text"].as_str().unwrap(), deltas.concat());
        assert!(reply["text"].as_str().unwrap().starts_with("hello from"));
        assert!(matches!(
            reply["finish_reason"].as_str(),
            Some("stop" | "length")
        ));
        let completion = reply["completion_tokens"].as_i64().unwrap();
        assert!(0 < completion && completion <= 24);
        assert!(reply["prompt_tokens"].as_i64().unwrap() > 0);

        let history = ok(
            &client,
            "chat.history",
            json!({"session_id": reply["session_id"]}),
        )
        .await;
        let messages = history["messages"].as_array().unwrap();
        let roles: Vec<&str> = messages
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["user", "assistant"]);
        assert_eq!(messages[1]["content"], reply["text"]);

        let resources = ok(&client, "resources.snapshot", json!({})).await["snapshot"].clone();
        assert_eq!(
            resources["reserved_bytes"],
            status["estimate"]["total_bytes"]
        );
        assert!(resources["measured_model_bytes"].as_i64().unwrap_or(0) > 0);

        let unloaded = ok(&client, "model.unload", json!({})).await;
        assert_eq!(unloaded["status"]["state"], "unloaded");
        wait_for(|| async move { !pid_alive(pid) }).await;
        let resources = ok(&client, "resources.snapshot", json!({})).await;
        assert_eq!(resources["snapshot"]["reserved_bytes"], 0);
        ok(&client, "memory.clear", json!({})).await;
    }
    let types = audit_types(&app).await;
    assert!(types.iter().any(|t| t == "model.load") && types.iter().any(|t| t == "model.unload"));
    client.close().await;
    app.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_without_model_is_refused() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    let client = connect(&app, "pytest").await;
    let err = remote(rpc(&client, "chat.send", json!({"text": "hi"})).await);
    assert_eq!(code(&err), "MODEL_NOT_LOADED");
    client.close().await;
    app.stop().await.unwrap();
}

// --------------------------------------------------------------------------- switching

#[tokio::test(flavor = "multi_thread")]
async fn second_load_conflicts_and_switch_replaces_engine() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    let client = connect(&app, "pytest").await;
    let (_, first) = load(&client, "tiny-mlx", None).await;
    let listing = ok(&client, "model.list", json!({})).await;
    let gguf = model_by_name(&listing, "tiny.gguf");

    let err = remote(
        rpc(
            &client,
            "model.load",
            json!({"model_id": gguf["id"], "params": small_params()}),
        )
        .await,
    );
    assert_eq!(code(&err), "CONFLICT"); // never two models resident at once

    let switched = ok(
        &client,
        "model.switch",
        json!({"model_id": gguf["id"], "params": small_params()}),
    )
    .await["status"]
        .clone();
    assert_eq!(switched["state"], "ready");
    assert_eq!(switched["model"]["id"], gguf["id"]);
    assert_ne!(switched["worker_pid"], first["worker_pid"]);
    let old = first["worker_pid"].as_i64().unwrap();
    wait_for(|| async move { !pid_alive(old) }).await;
    let reply = ok(
        &client,
        "chat.send",
        json!({"text": "hello", "overrides": {"max_tokens": 8}}),
    )
    .await;
    assert_eq!(reply["model_id"], gguf["id"]);
    client.close().await;
    app.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_switch_rolls_back_to_previous_model() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    // A GGUF whose metadata is valid but whose data is cut off: discovery accepts it, the engine
    // refuses to load it (the fake engine finds no spec for it).
    let dir = app.settings.models_dir();
    let good = std::fs::read(dir.join("tiny.gguf")).unwrap();
    std::fs::write(dir.join("broken.gguf"), &good[..good.len() / 2]).unwrap();
    let client = connect(&app, "pytest").await;
    let (mlx, _) = load(&client, "tiny-mlx", None).await;
    let broken = model_by_name(&ok(&client, "model.list", json!({})).await, "broken.gguf");

    let err = remote(
        rpc(
            &client,
            "model.switch",
            json!({"model_id": broken["id"], "params": small_params()}),
        )
        .await,
    );
    assert_eq!(code(&err), "MODEL_LOAD_FAILED");
    assert_eq!(err.payload.details["rolled_back"], true);
    assert_eq!(err.payload.details["previous_model_id"], mlx["id"]);

    let status = status(&client).await;
    assert_eq!(status["state"], "ready");
    assert_eq!(status["model"]["id"], mlx["id"]);
    let reply = ok(
        &client,
        "chat.send",
        json!({"text": "hi", "overrides": {"max_tokens": 4}}),
    )
    .await;
    assert_eq!(reply["model_id"], mlx["id"]);
    client.close().await;
    app.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_transitions_are_serialized() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    let dir = app.settings.models_dir();
    write_spec(&dir.join("tiny-mlx"), json!({"load_delay": 0.3}));
    write_spec(&dir.join("tiny.gguf"), json!({"load_delay": 0.3}));
    let client = connect(&app, "pytest").await;
    let listing = ok(&client, "model.list", json!({})).await;
    let mlx = model_by_name(&listing, "tiny-mlx");
    let gguf = model_by_name(&listing, "tiny.gguf");
    let other = connect(&app, "second").await;
    let (a, b) = tokio::join!(
        rpc(
            &client,
            "model.load",
            json!({"model_id": mlx["id"], "params": small_params()})
        ),
        rpc(
            &other,
            "model.load",
            json!({"model_id": gguf["id"], "params": small_params()})
        ),
    );
    other.close().await;
    let errors: Vec<String> = [a, b]
        .into_iter()
        .filter_map(|r| match r {
            Err(ClientError::Remote(e)) => Some(code(&e)),
            Err(e) => panic!("{e}"),
            Ok(_) => None,
        })
        .collect();
    assert_eq!(errors, ["CONFLICT"]);
    let snapshot = ok(&client, "resources.snapshot", json!({})).await["snapshot"].clone();
    let status = status(&client).await;
    assert_eq!(
        snapshot["reserved_bytes"],
        status["estimate"]["total_bytes"]
    ); // one reserved
    client.close().await;
    app.stop().await.unwrap();
}

// --------------------------------------------------------------------------- 15 GB cap

#[tokio::test(flavor = "multi_thread")]
async fn model_over_15gb_is_refused_before_any_engine_starts() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    sparse_gguf(
        &app.settings.models_dir().join("huge.gguf"),
        16 * GB as u64,
        json!({}),
    );
    let client = connect(&app, "pytest").await;
    let huge = model_by_name(&ok(&client, "model.list", json!({})).await, "huge.gguf");
    let estimate = ok(
        &client,
        "model.estimate",
        json!({"model_id": huge["id"], "params": small_params()}),
    )
    .await["estimate"]
        .clone();
    assert!(estimate["total_bytes"].as_i64().unwrap() > 15 * GB);
    assert_eq!(estimate["fits"], false);

    let err = remote(
        rpc(
            &client,
            "model.load",
            json!({"model_id": huge["id"], "params": small_params()}),
        )
        .await,
    );
    assert_eq!(code(&err), "MEMORY_CAP_EXCEEDED");
    assert_eq!(err.payload.details["budget_bytes"], 15 * GB);
    let status = status(&client).await;
    assert_eq!(status["state"], "unloaded");
    assert_eq!(status["worker_pid"], Value::Null);
    let snapshot = ok(&client, "resources.snapshot", json!({})).await;
    assert_eq!(snapshot["snapshot"]["reserved_bytes"], 0);
    client.close().await;
    app.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn cap_counts_kv_cache_and_overhead_not_just_weights() {
    // 14 GB of weights fits alone; the KV cache + overhead pushes it over.
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    sparse_gguf(
        &app.settings.models_dir().join("big.gguf"),
        14 * GB as u64,
        json!({}),
    );
    let client = connect(&app, "pytest").await;
    let big = model_by_name(&ok(&client, "model.list", json!({})).await, "big.gguf");
    let estimate = ok(
        &client,
        "model.estimate",
        json!({"model_id": big["id"], "params": small_params()}),
    )
    .await["estimate"]
        .clone();
    assert_eq!(estimate["weights_bytes"], 14 * GB);
    assert!(15 * GB < estimate["total_bytes"].as_i64().unwrap());
    let err = remote(
        rpc(
            &client,
            "model.load",
            json!({"model_id": big["id"], "params": small_params()}),
        )
        .await,
    );
    assert_eq!(code(&err), "MEMORY_CAP_EXCEEDED");
    client.close().await;
    app.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn switch_to_oversized_model_keeps_current_model() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    sparse_gguf(
        &app.settings.models_dir().join("huge.gguf"),
        16 * GB as u64,
        json!({}),
    );
    let client = connect(&app, "pytest").await;
    let (mlx, first) = load(&client, "tiny-mlx", None).await;
    let huge = model_by_name(&ok(&client, "model.list", json!({})).await, "huge.gguf");
    let err = remote(
        rpc(
            &client,
            "model.switch",
            json!({"model_id": huge["id"], "params": small_params()}),
        )
        .await,
    );
    assert_eq!(code(&err), "MEMORY_CAP_EXCEEDED");
    let status = status(&client).await;
    assert_eq!(status["model"]["id"], mlx["id"]);
    assert_eq!(status["worker_pid"], first["worker_pid"]); // never unloaded
    client.close().await;
    app.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn budget_can_be_lowered_but_never_raised_above_15gb() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    let client = connect(&app, "pytest").await;
    let err = remote(
        rpc(
            &client,
            "settings.update",
            json!({"values": {"resources.model_memory_budget_bytes": 15 * GB + 1}}),
        )
        .await,
    );
    assert_eq!(code(&err), "VALIDATION_FAILED");
    ok(
        &client,
        "settings.update",
        json!({"values": {"resources.model_memory_budget_bytes": 4 * GB}}),
    )
    .await;
    let snapshot = ok(&client, "resources.snapshot", json!({})).await;
    assert_eq!(snapshot["snapshot"]["budget_bytes"], 4 * GB);

    // The fake engine ignores the file's bytes, so this loads while the estimator counts 2 GB.
    sparse_gguf(
        &app.settings.models_dir().join("padded.gguf"),
        2 * GB as u64,
        json!({}),
    );
    let (_, status) = load(&client, "padded.gguf", None).await;
    assert!(status["estimate"]["total_bytes"].as_i64().unwrap() > 2 * GB);
    let err = remote(
        rpc(
            &client,
            "settings.update",
            json!({"values": {"resources.model_memory_budget_bytes": 2 * GB}}),
        )
        .await,
    );
    assert_eq!(code(&err), "CONFLICT"); // cannot drop the budget below what is reserved
    let snapshot = ok(&client, "resources.snapshot", json!({})).await;
    assert_eq!(snapshot["snapshot"]["budget_bytes"], 4 * GB);
    client.close().await;
    app.stop().await.unwrap();
}

#[test]
fn config_rejects_budget_above_hard_cap() {
    let tmp = short_tmp();
    let err = try_settings(
        tmp.path(),
        json!({"resources": {"model_memory_budget_bytes": 15 * GB + 1}}),
    )
    .unwrap_err();
    assert!(
        serde_json::to_string(&err.details)
            .unwrap()
            .contains("model_memory_budget_bytes"),
        "{err:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn measured_memory_over_budget_kills_the_engine() {
    // The estimate fits a 256 MiB budget, the real process does not: the monitor stops it.
    let tmp = short_tmp();
    let app = factory(
        tmp.path(),
        json!({
            "resources": {"model_memory_budget_bytes": 256 * 1024 * 1024},
            "models": {"engine_overhead_bytes": 0, "overhead_fraction": 0.0,
                       "memory_sample_interval_ms": 50},
        }),
    )
    .await;
    mlx_model(
        &app.settings.models_dir().join("wide-mlx"),
        json!({"reply": "x", "never_stop": true, "token_delay": 0.01,
               "memory_bytes": 320 * 1024 * 1024}),
    );
    let client = connect(&app, "pytest").await;
    let wide = model_by_name(&ok(&client, "model.list", json!({})).await, "wide-mlx");
    let params = params_with(json!({"context_length": 256, "max_tokens": 64}));
    let estimate = ok(
        &client,
        "model.estimate",
        json!({"model_id": wide["id"], "params": params}),
    )
    .await;
    assert_eq!(estimate["estimate"]["fits"], true);
    let pid = match rpc_with(
        &client,
        "model.load",
        json!({"model_id": wide["id"], "params": params}),
        Some(300_000),
        None,
    )
    .await
    {
        Ok(loaded) => {
            let pid = loaded["status"]["worker_pid"].as_i64();
            let mut failed = false;
            for _ in 0..20 {
                if rpc(
                    &client,
                    "chat.send",
                    json!({"text": "hello", "overrides": {"max_tokens": 64}}),
                )
                .await
                .is_err()
                {
                    failed = true;
                    break;
                }
            }
            assert!(failed, "the engine kept answering over its budget");
            pid
        }
        Err(e) => {
            assert_eq!(code(&remote(Err(e))), "MEMORY_CAP_EXCEEDED");
            None
        }
    };
    wait_for(|| async {
        matches!(
            status(&client).await["state"].as_str(),
            Some("failed" | "unloaded")
        )
    })
    .await;
    assert_eq!(status(&client).await["worker_pid"], Value::Null);
    if let Some(pid) = pid {
        wait_for(|| async move { !pid_alive(pid) }).await;
    }
    assert!(audit_types(&app)
        .await
        .iter()
        .any(|t| t == "model.memory_cap_kill"));
    let snapshot = ok(&client, "resources.snapshot", json!({})).await;
    assert_eq!(snapshot["snapshot"]["reserved_bytes"], 0);
    client.close().await;
    app.stop().await.unwrap();
}

// --------------------------------------------------------------------------- crashes

#[tokio::test(flavor = "multi_thread")]
async fn engine_crash_is_reported_and_restarted() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    let client = connect(&app, "pytest").await;
    let (model, before) = load(&client, "tiny.gguf", None).await;
    let old = before["worker_pid"].as_i64().unwrap();
    kill9(old);
    wait_for(|| async {
        let s = status(&client).await;
        s["state"] == "ready" && s["worker_pid"].as_i64().is_some_and(|p| p != old)
    })
    .await;
    let after = status(&client).await;
    assert_eq!(after["crash_count"], 1);
    assert_eq!(after["model"]["id"], model["id"]);
    assert!(audit_types(&app).await.iter().any(|t| t == "model.crash"));
    let reply = ok(
        &client,
        "chat.send",
        json!({"text": "still there?", "overrides": {"max_tokens": 4}}),
    )
    .await;
    assert!(reply["completion_tokens"].as_i64().unwrap() > 0);
    client.close().await;
    app.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn crash_during_generation_fails_the_request_cleanly() {
    let tmp = short_tmp();
    let app = with_endless(
        tmp.path(),
        json!({"models": {"auto_restart_on_crash": false}}),
    )
    .await;
    let client = Arc::new(connect(&app, "pytest").await);
    let (_, status_) = load(&client, "endless.gguf", Some(endless_params())).await;
    let task = streaming_chat(&client).await;
    kill9(status_["worker_pid"].as_i64().unwrap());
    let err = remote(task.await.unwrap());
    assert_eq!(code(&err), "MODEL_CRASHED");
    assert!(err.remote_retryable());
    wait_for(|| state_is(&client, "crashed")).await;
    client.close().await;
    app.stop().await.unwrap();
}

// --------------------------------------------------------------------------- cancellation & tasks

#[tokio::test(flavor = "multi_thread")]
async fn cancel_generation_from_the_dashboard() {
    for engine_file in ["endless-mlx", "endless.gguf"] {
        let tmp = short_tmp();
        let app = with_endless(tmp.path(), json!({})).await;
        let chat = Arc::new(connect(&app, "chat").await);
        let dashboard = connect(&app, "dashboard").await;
        load(&chat, engine_file, Some(endless_params())).await;
        let task = streaming_chat(&chat).await;
        let snap = ok(&dashboard, "dashboard.snapshot", json!({})).await;
        let running: Vec<&Value> = snap["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["kind"] == "generation")
            .collect();
        assert_eq!(running.len(), 1, "{snap}");
        assert_eq!(running[0]["cancellable"], true);
        assert_eq!(running[0]["client_name"], "chat");
        assert_eq!(snap["model"]["state"], "generating");
        let result = ok(
            &dashboard,
            "tasks.cancel",
            json!({"task_id": running[0]["id"]}),
        )
        .await;
        assert_eq!(result["cancelled"], true);
        let reply = tokio::time::timeout(Duration::from_secs(30), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(reply["finish_reason"], "cancelled");
        let tokens = reply["completion_tokens"].as_i64().unwrap();
        assert!(0 < tokens && tokens < 30000);
        assert_eq!(
            ok(&dashboard, "tasks.list", json!({})).await["tasks"],
            json!([])
        );
        assert!(state_is(&dashboard, "ready").await);
        // the engine is idle and usable again
        let again = ok(
            &chat,
            "chat.send",
            json!({"text": "again", "overrides": {"max_tokens": 5}}),
        )
        .await;
        assert_eq!(again["finish_reason"], "length");
        chat.close().await;
        dashboard.close().await;
        app.stop().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn request_cancel_stops_generation_and_keeps_partial_reply() {
    let tmp = short_tmp();
    let app = with_endless(tmp.path(), json!({})).await;
    let client = Arc::new(connect(&app, "pytest").await);
    load(&client, "endless-mlx", Some(endless_params())).await;
    let (first, handler) = first_event();
    let message = envelope(
        "chat.send",
        json!({"text": "go", "overrides": {"max_tokens": 30000}}),
        Some(120_000),
    );
    let request_id = message.request_id;
    let c = client.clone();
    let task = tokio::spawn(async move { c.request(&message, None, Some(handler)).await });
    tokio::time::timeout(Duration::from_secs(30), first.notified())
        .await
        .unwrap();
    client.cancel(request_id).await.unwrap();
    let response = tokio::time::timeout(Duration::from_secs(30), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    match response.message {
        ServerMessage::Error(e) => assert_eq!(e.code.as_str(), "CANCELLED"),
        other => panic!("{other:?}"),
    }
    let history = ok(&client, "chat.history", json!({})).await;
    let messages = history["messages"].as_array().unwrap();
    let roles: Vec<&str> = messages
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["user", "assistant"]);
    assert!(!messages[1]["content"].as_str().unwrap().is_empty()); // what was streamed is kept
    assert!(state_is(&client, "ready").await);
    client.close().await;
    app.stop().await.unwrap();
}

// --------------------------------------------------------------------------- sleep / wake

#[tokio::test(flavor = "multi_thread")]
async fn sleep_cancels_generation_and_refuses_work_until_wake() {
    let tmp = short_tmp();
    let app = with_endless(tmp.path(), json!({})).await;
    let client = Arc::new(connect(&app, "pytest").await);
    let (_, before) = load(&client, "endless-mlx", Some(endless_params())).await;
    let task = streaming_chat(&client).await;
    let ack = ok(&client, "system.power", json!({"event": "sleep"})).await;
    assert_eq!(ack["suspended"], true);
    assert_eq!(ack["cancelled_generations"], 1);
    let reply = tokio::time::timeout(Duration::from_secs(30), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(reply["finish_reason"], "cancelled");

    let err = remote(rpc(&client, "chat.send", json!({"text": "while asleep"})).await);
    assert_eq!(code(&err), "SUSPENDED");
    assert!(err.remote_retryable());
    assert_eq!(
        ok(&client, "dashboard.snapshot", json!({})).await["suspended"],
        true
    );

    let ack = ok(&client, "system.power", json!({"event": "wake"})).await;
    assert_eq!(ack["suspended"], false);
    assert_eq!(ack["model_state"], "ready");
    let after = status(&client).await;
    assert_eq!(after["worker_pid"], before["worker_pid"]); // stayed loaded across sleep
    let reply = ok(
        &client,
        "chat.send",
        json!({"text": "awake", "overrides": {"max_tokens": 3}}),
    )
    .await;
    assert_eq!(reply["completion_tokens"], 3);
    let types = audit_types(&app).await;
    assert!(types.iter().any(|t| t == "system.sleep") && types.iter().any(|t| t == "system.wake"));
    client.close().await;
    app.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn wake_detects_engine_that_died_during_sleep() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    let client = connect(&app, "pytest").await;
    let (_, before) = load(&client, "tiny.gguf", None).await;
    ok(&client, "system.power", json!({"event": "sleep"})).await;
    let old = before["worker_pid"].as_i64().unwrap();
    kill9(old);
    ok(&client, "system.power", json!({"event": "wake"})).await;
    wait_for(|| async {
        let s = status(&client).await;
        s["state"] == "ready" && s["worker_pid"].as_i64().is_some_and(|p| p != old)
    })
    .await;
    client.close().await;
    app.stop().await.unwrap();
}

// --------------------------------------------------------------------------- background persistence

#[tokio::test(flavor = "multi_thread")]
async fn model_and_core_keep_running_when_the_ui_disconnects() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    let ui = connect(&app, "LocalAIAssistant").await;
    let (model, before) = load(&ui, "tiny-mlx", None).await;
    let session = ok(
        &ui,
        "chat.send",
        json!({"text": "remember me", "overrides": {"max_tokens": 4}}),
    )
    .await["session_id"]
        .clone();
    ui.close().await; // chat window closed / app quit
    tokio::time::sleep(Duration::from_millis(1500)).await;

    assert!(pid_alive(before["worker_pid"].as_i64().unwrap()));
    let ui2 = connect(&app, "LocalAIAssistant").await;
    let again = status(&ui2).await;
    assert_eq!(again["state"], "ready");
    assert_eq!(again["worker_pid"], before["worker_pid"]);
    assert_eq!(again["model"]["id"], model["id"]);
    let history = ok(&ui2, "chat.history", json!({})).await;
    assert_eq!(history["session"]["id"], session);
    assert_eq!(history["messages"][0]["content"], "remember me");
    let reply = ok(
        &ui2,
        "chat.send",
        json!({"text": "back", "overrides": {"max_tokens": 4}}),
    )
    .await;
    assert_eq!(reply["session_id"], session);
    ui2.close().await;
    app.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn core_stop_shuts_the_engine_down() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    let client = connect(&app, "pytest").await;
    let (_, status) = load(&client, "tiny.gguf", None).await;
    client.close().await;
    app.stop().await.unwrap();
    let pid = status["worker_pid"].as_i64().unwrap();
    wait_for(|| async move { !pid_alive(pid) }).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_model_is_loaded_by_the_core_itself() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    let client = connect(&app, "pytest").await;
    let mlx = model_by_name(&ok(&client, "model.list", json!({})).await, "tiny-mlx");
    ok(
        &client,
        "settings.update",
        json!({"values": {"model.default_id": mlx["id"], "model.load_on_startup": true,
                          "inference.context_length": 2048, "inference.max_response_length": 64}}),
    )
    .await;
    client.close().await;
    app.stop().await.unwrap();

    let restarted = start(app.settings.clone()).await;
    let c = connect(&restarted, "pytest").await;
    wait_for(|| state_is(&c, "ready")).await;
    let status = status(&c).await;
    assert_eq!(status["model"]["id"], mlx["id"]);
    assert_eq!(status["params"]["context_length"], 2048);
    c.close().await;
    restarted.stop().await.unwrap();
}

// --------------------------------------------------------------------------- approvals

#[tokio::test(flavor = "multi_thread")]
async fn custom_path_outside_models_dir_needs_approval() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    let outside = gguf_model(&tmp.path().join("external/ext.gguf"), json!({}));
    let requester = Arc::new(connect(&app, "chat").await);
    let dashboard = connect(&app, "dashboard").await;
    let register = |path: std::path::PathBuf| {
        let r = requester.clone();
        tokio::spawn(async move {
            rpc_with(
                &r,
                "model.register_custom",
                json!({"path": path.display().to_string()}),
                Some(60_000),
                None,
            )
            .await
        })
    };
    let has_approval = || async {
        !ok(&dashboard, "approvals.list", json!({})).await["approvals"]
            .as_array()
            .unwrap()
            .is_empty()
    };

    let pending = register(outside.clone());
    wait_for(has_approval).await;
    let approval = ok(&dashboard, "approvals.list", json!({})).await["approvals"][0].clone();
    let resolved = outside.canonicalize().unwrap().display().to_string();
    assert_eq!(approval["capability"], "file.read");
    assert_eq!(approval["resource"], resolved.as_str());
    assert_eq!(approval["requester"], "chat");
    let tasks = ok(&dashboard, "tasks.list", json!({})).await;
    let kinds: Vec<&str> = tasks["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["approval_wait"]);

    ok(
        &dashboard,
        "approvals.decide",
        json!({"approval_id": approval["id"], "allow": true, "scope": "once"}),
    )
    .await;
    let registered = tokio::time::timeout(Duration::from_secs(10), pending)
        .await
        .unwrap()
        .unwrap()
        .unwrap()["model"]
        .clone();
    assert_eq!(registered["source"], "custom");
    assert_eq!(registered["path"], resolved.as_str());
    let listing = ok(&dashboard, "model.list", json!({})).await;
    assert!(listing["models"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["id"] == registered["id"]));

    let second = gguf_model(&tmp.path().join("external2/ext.gguf"), json!({}));
    let denied = register(second);
    wait_for(has_approval).await;
    let approval = ok(&dashboard, "approvals.list", json!({})).await["approvals"][0].clone();
    ok(
        &dashboard,
        "approvals.decide",
        json!({"approval_id": approval["id"], "allow": false}),
    )
    .await;
    let err = remote(denied.await.unwrap());
    assert_eq!(code(&err), "PERMISSION_DENIED");
    requester.close().await;
    dashboard.close().await;
    app.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn custom_path_inside_models_dir_needs_no_approval() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    let extra = gguf_model(&app.settings.models_dir().join("sub/x.gguf"), json!({}));
    let client = connect(&app, "pytest").await;
    let registered = ok(
        &client,
        "model.register_custom",
        json!({"path": extra.display().to_string()}),
    )
    .await["model"]
        .clone();
    assert_eq!(registered["available"], true);
    let removed = ok(
        &client,
        "model.unregister_custom",
        json!({"model_id": registered["id"]}),
    )
    .await;
    assert_eq!(removed["removed"], true);
    client.close().await;
    app.stop().await.unwrap();
}

// --------------------------------------------------------------------------- settings & memory

#[tokio::test(flavor = "multi_thread")]
async fn memory_stats_and_clear() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    let client = connect(&app, "pytest").await;
    load(&client, "tiny.gguf", None).await;
    ok(
        &client,
        "chat.send",
        json!({"text": "one", "overrides": {"max_tokens": 3}}),
    )
    .await;
    let stats = ok(&client, "memory.stats", json!({})).await["stats"].clone();
    assert_eq!(
        (stats["messages"].as_i64(), stats["sessions"].as_i64()),
        (Some(2), Some(1))
    );
    let cleared = ok(&client, "memory.clear", json!({})).await;
    assert_eq!(cleared["messages_deleted"], 2);
    let stats = ok(&client, "memory.stats", json!({})).await;
    assert_eq!(stats["stats"]["messages"], 0);
    client.close().await;
    app.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn persist_chat_off_keeps_nothing() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    let client = connect(&app, "pytest").await;
    load(&client, "tiny.gguf", None).await;
    ok(
        &client,
        "settings.update",
        json!({"values": {"memory.persist_chat": false}}),
    )
    .await;
    let reply = ok(
        &client,
        "chat.send",
        json!({"text": "secret", "overrides": {"max_tokens": 3}}),
    )
    .await;
    assert_eq!(reply["message_id"], Value::Null);
    let stats = ok(&client, "memory.stats", json!({})).await;
    assert_eq!(stats["stats"]["messages"], 0);
    client.close().await;
    app.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn small_context_chat_keeps_answering() {
    // A 512-token model context: every turn still gets a reply while the context lifecycle
    // (prepare / urgent consolidation) runs against the engine's token counts.
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    let client = connect(&app, "pytest").await;
    load(
        &client,
        "tiny.gguf",
        Some(params_with(
            json!({"context_length": 512, "max_tokens": 24}),
        )),
    )
    .await;
    for i in 0..6 {
        let reply = ok(
            &client,
            "chat.send",
            json!({"text": format!("message {i}: hello there")}),
        )
        .await;
        assert!(!reply["text"].as_str().unwrap().is_empty(), "{i}");
        assert!(reply["completion_tokens"].as_i64().unwrap() > 0, "{i}");
    }
    let status = ok(&client, "context.status", json!({})).await["status"].clone();
    // The window is the model's 512 tokens, not the 100K budget.
    assert_eq!(status["limit_tokens"], 512);
    assert_eq!(status["live_messages"], 12);
    client.close().await;
    app.stop().await.unwrap();
}

// --------------------------------------------------------------------------- engine options

#[tokio::test(flavor = "multi_thread")]
async fn engine_options_from_settings_reach_the_engine_on_the_next_load() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    let dir = app.settings.models_dir();
    let log = tmp.path().join("loads.jsonl");
    let spec = json!({"reply": "ok", "load_log": log.to_string_lossy()});
    gguf_model(&dir.join("opts.gguf"), spec.clone());
    mlx_model(&dir.join("opts-mlx"), spec);
    let client = connect(&app, "pytest").await;
    ok(
        &client,
        "settings.update",
        json!({"values": {
            "inference.llama_cpp.gpu_layers": 0,
            "inference.llama_cpp.threads": 2,
            "inference.llama_cpp.repeat_penalty": 1.2,
            "inference.mlx.cache_limit_mb": 64,
            "inference.mlx.min_p": 0.1,
        }}),
    )
    .await;
    load(&client, "opts.gguf", None).await;
    ok(&client, "model.unload", json!({})).await;
    load(&client, "opts-mlx", None).await;
    ok(&client, "model.unload", json!({})).await;
    let lines: Vec<Value> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0]["engine"], "llama_cpp");
    assert_eq!(
        lines[0]["options"],
        json!({"gpu_layers": 0, "batch_size": 512, "threads": 2, "flash_attention": false,
               "use_mmap": true, "min_p": 0.0, "repeat_penalty": 1.2, "seed": -1})
    );
    assert_eq!(lines[1]["engine"], "mlx");
    assert_eq!(
        lines[1]["options"],
        json!({"cache_limit_mb": 64, "min_p": 0.1, "repetition_penalty": 1.0, "seed": -1})
    );
    client.close().await;
    app.stop().await.unwrap();
}
