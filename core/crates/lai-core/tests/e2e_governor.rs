//! The Resource Governor through the real core (Phase 8): system pressure replayed from a recorded
//! trace (`governor.source = "recorded"`) and from a real helper *process* (`"native"` with the
//! scripted stand-in `lai-infra-screen/tests/fake_helper.py` answering `system.pressure`), the
//! level and its policy in `resources.snapshot`, every consumer degrading over the real socket
//! (pacing and reply length of a real generation, the context limit, the screen capture interval),
//! the 15 GB model cap untouched, the audit trail, and `resources.adaptive_throttling`.

mod common;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use common::*;
use lai_contracts::components::governor::{PressureSample, ThermalState};
use lai_infra_ipc::IpcClient;

fn line(sample: &PressureSample) -> String {
    format!("{}\n", serde_json::to_string(sample).unwrap())
}

fn thermal(state: ThermalState) -> PressureSample {
    PressureSample {
        thermal_state: state,
        ..PressureSample::calm()
    }
}

fn append(trace: &Path, sample: &PressureSample, n: usize) {
    let mut text = std::fs::read_to_string(trace).unwrap_or_default();
    for _ in 0..n {
        text.push_str(&line(sample));
    }
    std::fs::write(trace, text).unwrap();
}

async fn governor(client: &IpcClient) -> Value {
    ok(client, "resources.snapshot", json!({})).await["snapshot"]["governor"].clone()
}

async fn wait_level(client: &IpcClient, level: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let g = governor(client).await;
        if g["level"] == level {
            return g;
        }
        assert!(Instant::now() < deadline, "level {level} not reached: {g}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// One chat turn against the endless model: (reply tokens, finish reason, wall time).
async fn turn(client: &IpcClient, session: &Value) -> (i64, String, Duration) {
    let started = Instant::now();
    let reply = rpc_with(
        client,
        "chat.send",
        json!({"session_id": session, "text": "계속 말해 주세요", "overrides": {"max_tokens": 40}}),
        Some(120_000),
        None,
    )
    .await
    .unwrap();
    (
        reply["completion_tokens"].as_i64().unwrap(),
        reply["finish_reason"].as_str().unwrap().to_string(),
        started.elapsed(),
    )
}

async fn context_limit(client: &IpcClient, session: &Value) -> i64 {
    ok(client, "context.status", json!({"session_id": session})).await["status"]["limit_tokens"]
        .as_i64()
        .unwrap()
}

async fn screen_interval(client: &IpcClient) -> i64 {
    ok(client, "screen.status", json!({})).await["status"]["capture_interval_seconds"]
        .as_i64()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn governor_degrades_every_consumer_and_recovers() {
    let tmp = short_tmp();
    let trace = tmp.path().join("pressure.jsonl");
    std::fs::write(&trace, line(&PressureSample::calm())).unwrap();
    let app = factory(
        tmp.path(),
        json!({"governor": {
            "source": "recorded",
            "recorded_trace": trace.display().to_string(),
            "sample_interval_ms": 30,
        }}),
    )
    .await;
    let client = connect(&app, "LocalAIAssistant").await;
    let dir = app.settings.models_dir();
    write_spec(
        &dir.join("tiny.gguf"),
        json!({"reply": "na ", "never_stop": true, "token_delay": 0.001}),
    );
    load(
        &client,
        "tiny.gguf",
        Some(params_with(
            json!({"context_length": 32768, "max_tokens": 512}),
        )),
    )
    .await;
    ok(
        &client,
        "settings.update",
        json!({"values": {"memory.context_token_budget": 24000}}),
    )
    .await;

    // ---- NOMINAL: settings pass through, no pacing
    let g = wait_level(&client, "nominal").await;
    assert_eq!(g["enabled"], true);
    assert_eq!(g["source"], "recorded");
    assert_eq!(g["sample_interval_ms"], 30);
    assert_eq!(g["helper_pid"], Value::Null);
    assert_eq!(g["policy"]["level"], "nominal");
    let budget =
        ok(&client, "resources.snapshot", json!({})).await["snapshot"]["budget_bytes"].clone();
    assert_eq!(budget, json!(15 * GB));
    let first = ok(
        &client,
        "chat.send",
        json!({"text": "안녕", "overrides": {"max_tokens": 40}}),
    )
    .await;
    let session = first["session_id"].clone();
    assert_eq!(first["completion_tokens"], 40);
    assert_eq!(context_limit(&client, &session).await, 24000);
    assert_eq!(screen_interval(&client).await, 30);

    // ---- REDUCED (thermal fair, three samples)
    append(&trace, &thermal(ThermalState::Fair), 3);
    let g = wait_level(&client, "reduced").await;
    assert_eq!(g["last_transition"]["from"], "nominal");
    assert_eq!(g["last_transition"]["reasons"], json!(["thermal=fair"]));
    assert_eq!(g["signals"]["thermal_state"], "fair");
    assert_eq!(context_limit(&client, &session).await, 18000);
    assert_eq!(screen_interval(&client).await, 60);
    let (tokens, _, took) = turn(&client, &session).await;
    assert_eq!(tokens, 40);
    // 250 ms before the start + 15 ms between each of the 40 steps (the engine is paused).
    assert!(took >= Duration::from_millis(250 + 39 * 15), "{took:?}");

    // ---- CONSTRAINED (memory: 2.5 of 32 GB free)
    append(
        &trace,
        &PressureSample {
            memory_available_bytes: 2_684_354_560,
            ..PressureSample::calm()
        },
        3,
    );
    let g = wait_level(&client, "constrained").await;
    assert_eq!(
        g["last_transition"]["reasons"],
        json!(["memory_available=8%"])
    );
    assert_eq!(g["policy"]["background_consolidation"], false);
    assert_eq!(context_limit(&client, &session).await, 12000);
    assert_eq!(screen_interval(&client).await, 120);
    let (tokens, reason, took) = turn(&client, &session).await;
    assert_eq!((tokens, reason.as_str()), (20, "length"));
    assert!(took >= Duration::from_millis(1000 + 19 * 60), "{took:?}");

    // ---- CRITICAL (thermal critical): periodic capture paused, shortest replies
    append(&trace, &thermal(ThermalState::Critical), 3);
    let g = wait_level(&client, "critical").await;
    assert_eq!(g["policy"]["inference_delay_ms"], 3000);
    assert_eq!(context_limit(&client, &session).await, 6000);
    assert_eq!(screen_interval(&client).await, 0);
    let (tokens, _, took) = turn(&client, &session).await;
    // 40 × 0.25 = 10, raised to the 16-token floor.
    assert_eq!(tokens, 16);
    assert!(took >= Duration::from_millis(3000 + 15 * 200), "{took:?}");
    // The model memory cap is the same at every level.
    let snapshot = ok(&client, "resources.snapshot", json!({})).await["snapshot"].clone();
    assert_eq!(snapshot["budget_bytes"], budget);
    assert_eq!(snapshot["hard_cap_bytes"], json!(15 * GB));

    // ---- recovery: five calm samples step down to the worst of them
    append(&trace, &PressureSample::calm(), 5);
    let g = wait_level(&client, "nominal").await;
    assert_eq!(g["last_transition"]["from"], "critical");
    assert_eq!(context_limit(&client, &session).await, 24000);
    assert_eq!(screen_interval(&client).await, 30);
    let (tokens, _, _) = turn(&client, &session).await;
    assert_eq!(tokens, 40);

    // ---- adaptive throttling off under pressure: NOMINAL at once, nothing sampled
    append(&trace, &thermal(ThermalState::Critical), 3);
    wait_level(&client, "critical").await;
    ok(
        &client,
        "settings.update",
        json!({"values": {"resources.adaptive_throttling": false}}),
    )
    .await;
    let g = governor(&client).await;
    assert_eq!(g["enabled"], false);
    assert_eq!(g["level"], "nominal");
    assert_eq!(
        g["last_transition"]["reasons"],
        json!(["resources.adaptive_throttling=off"])
    );
    assert_eq!(g["pending"], Value::Null);
    assert_eq!(screen_interval(&client).await, 30);
    assert_eq!(context_limit(&client, &session).await, 24000);
    let samples = g["samples"].as_i64().unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        governor(&client).await["samples"].as_i64().unwrap(),
        samples
    );
    // On again: from NOMINAL, counting afresh (the trace still says CRITICAL).
    ok(
        &client,
        "settings.update",
        json!({"values": {"resources.adaptive_throttling": true}}),
    )
    .await;
    wait_level(&client, "critical").await;

    // ---- every change is in the audit trail; the dashboard carries the same state
    let audits = audit_types(&app).await;
    assert!(
        audits
            .iter()
            .filter(|t| *t == "resources.governor_level")
            .count()
            >= 6,
        "{audits:?}"
    );
    let dash = ok(&client, "dashboard.snapshot", json!({})).await;
    assert_eq!(
        dash.pointer("/resources/governor/level"),
        Some(&json!("critical")),
        "{dash}"
    );
    let health = ok(&client, "system.health", json!({})).await;
    assert!(health.to_string().contains("resource_governor"));

    app.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn governor_samples_a_helper_process_and_stops_it_when_off() {
    let tmp = short_tmp();
    let fake = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../lai-infra-screen/tests/fake_helper.py")
        .canonicalize()
        .unwrap();
    let trace = tmp.path().join("pressure.jsonl");
    std::fs::write(&trace, line(&PressureSample::calm())).unwrap();
    std::env::set_var("LAI_NATIVE_HELPER", &fake);
    std::env::set_var("LAI_FAKE_HELPER_PRESSURE", &trace);
    std::env::set_var("LAI_FAKE_HELPER_LOG", tmp.path().join("helper-ops.log"));
    let calls = tmp.path().join("helper-calls.jsonl");
    std::env::set_var("LAI_FAKE_HELPER_CALLS", &calls);

    let settings = make_settings(
        tmp.path(),
        json!({"governor": {"source": "native", "sample_interval_ms": 30}}),
    );
    let app = start(settings).await;
    let client = connect(&app, "LocalAIAssistant").await;

    let deadline = Instant::now() + Duration::from_secs(30);
    let pid = loop {
        let g = governor(&client).await;
        if let Some(pid) = g["helper_pid"].as_i64() {
            if g["samples"].as_i64().unwrap() > 0 {
                break pid;
            }
        }
        assert!(Instant::now() < deadline, "no helper sample: {g}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert!(pid_alive(pid));
    let g = governor(&client).await;
    assert_eq!(g["source"], "native");
    assert_eq!(g["signals"]["power_source"], "ac");

    append(&trace, &thermal(ThermalState::Serious), 3);
    let g = wait_level(&client, "constrained").await;
    assert_eq!(g["reasons"], json!(["thermal=serious"]));
    assert_eq!(g["helper_pid"], json!(pid));
    // Every sample names the assistant's own processes (this core at least), so the helper can
    // leave their GPU time out of the other apps' share.
    let own = i64::from(std::process::id());
    let sent: Vec<Value> = std::fs::read_to_string(&calls)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(!sent.is_empty());
    for call in &sent {
        assert_eq!(call["op"], "system.pressure");
        assert!(
            call["args"]["exclude_pids"]
                .as_array()
                .unwrap()
                .contains(&json!(own)),
            "{call}"
        );
    }

    // GPU: other apps keep the GPU busy (no model is generating here, so the device total counts
    // as theirs) -> the assistant's inference yields; a sample without GPU data is no signal.
    let gpu = |total: Option<f64>| PressureSample {
        gpu_utilization: total,
        ..PressureSample::calm()
    };
    append(&trace, &gpu(None), 5);
    wait_level(&client, "nominal").await;
    append(&trace, &gpu(Some(0.9)), 3);
    let g = wait_level(&client, "constrained").await;
    assert_eq!(g["reasons"], json!(["gpu_other=90%"]));
    assert_eq!(g["signals"]["gpu_other_utilization"], json!(0.9));
    assert_eq!(g["policy"]["token_pause_ms"], 60);

    // Off: the helper process is stopped.
    ok(
        &client,
        "settings.update",
        json!({"values": {"resources.adaptive_throttling": false}}),
    )
    .await;
    wait_for(|| async move { !pid_alive(pid) }).await;
    assert_eq!(governor(&client).await["helper_pid"], Value::Null);

    // On: a new helper is started on use; stopping the core leaves no process behind.
    ok(
        &client,
        "settings.update",
        json!({"values": {"resources.adaptive_throttling": true}}),
    )
    .await;
    let deadline = Instant::now() + Duration::from_secs(30);
    let again = loop {
        if let Some(p) = governor(&client).await["helper_pid"].as_i64() {
            break p;
        }
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert_ne!(again, pid);
    app.stop().await.unwrap();
    wait_for(|| async move { !pid_alive(again) }).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_level_change_reaches_a_generation_that_is_already_running() {
    let tmp = short_tmp();
    let trace = tmp.path().join("pressure.jsonl");
    std::fs::write(&trace, line(&thermal(ThermalState::Critical))).unwrap();
    let app = factory(
        tmp.path(),
        json!({"governor": {
            "source": "recorded",
            "recorded_trace": trace.display().to_string(),
            "sample_interval_ms": 30,
        }}),
    )
    .await;
    let client = Arc::new(connect(&app, "LocalAIAssistant").await);
    // No rest after each step: only the pause is measured here.
    ok(
        &client,
        "settings.update",
        json!({"values": {"inference.effort": "high"}}),
    )
    .await;
    let dir = app.settings.models_dir();
    write_spec(
        &dir.join("tiny.gguf"),
        // Slow enough that its pieces are not all sent together (see `DELTA_EVERY`).
        json!({"reply": "na ", "never_stop": true, "token_delay": 0.02}),
    );
    load(
        &client,
        "tiny.gguf",
        Some(params_with(
            json!({"context_length": 32768, "max_tokens": 512}),
        )),
    )
    .await;
    wait_level(&client, "critical").await;
    // A long reply at CRITICAL: 200 ms between steps (the 25 % reply limit leaves 100 tokens).
    let times = Arc::new(std::sync::Mutex::new(Vec::<Instant>::new()));
    let seen = times.clone();
    let handler: lai_infra_ipc::client::EventHandler =
        Arc::new(move |_| seen.lock().unwrap().push(Instant::now()));
    let c = client.clone();
    let chat = tokio::spawn(async move {
        rpc_with(
            &c,
            "chat.send",
            json!({"text": "go", "overrides": {"max_tokens": 400}}),
            Some(120_000),
            Some(handler),
        )
        .await
        .unwrap()
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    while times.lock().unwrap().len() < 3 {
        assert!(Instant::now() < deadline, "no deltas");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The pressure ends while the reply is being written: it speeds up at once.
    append(&trace, &PressureSample::calm(), 5);
    wait_level(&client, "nominal").await;
    let reply = chat.await.unwrap();
    assert_eq!(reply["completion_tokens"], 100);
    let times = times.lock().unwrap().clone();
    let gaps: Vec<Duration> = times.windows(2).map(|w| w[1] - w[0]).collect();
    assert!(gaps[0] >= Duration::from_millis(150), "{:?}", &gaps[..3]);
    let tail = &gaps[gaps.len() - 20..];
    assert!(
        tail.iter().all(|g| *g < Duration::from_millis(100)),
        "the generation kept the old pause: {tail:?}"
    );
    app.stop().await.unwrap();
}
