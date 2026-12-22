//! Phase 9: every component of the core in one run, over the real socket, the way the app uses it.
//!
//! One core with the tiny models (real engine worker process, scripted fake engine) and the
//! scripted native helper process (`lai-infra-screen/tests/fake_helper.py`): health → model load →
//! chat → memory → agent task with a tool → screen capture → scheduled reminder → automation
//! status → resources and the Resource Governor → embeddings status → sleep / wake → backup →
//! clean shutdown (no subprocess, socket, token or SQLite handle left) → restart on the same data
//! (history, memory and the agent task are still there) → a second clean shutdown.
//!
//! One test function: the helper is configured through the process environment.

mod common;

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use common::*;
use lai_contracts::base::Timestamp;

fn helper_script(tmp: &Path) -> std::path::PathBuf {
    let fake = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../lai-infra-screen/tests/fake_helper.py")
        .canonicalize()
        .unwrap();
    let script = tmp.join("script.json");
    std::fs::write(
        &script,
        json!({
            "idle_seconds": [10.0],
            "frontmost": [{"bundle_id": "com.apple.Notes", "name": "Notes", "pid": 9}],
            "frames": [
                {"frontmost": {"bundle_id": "com.apple.Notes", "name": "Notes", "pid": 9},
                 "hash": "00000000000000ff", "text": "Integration notes"},
            ],
            "automation_permissions": {"accessibility": false, "automation_targets": []},
        })
        .to_string(),
    )
    .unwrap();
    std::env::set_var("LAI_NATIVE_HELPER", &fake);
    std::env::set_var("LAI_FAKE_HELPER_SCRIPT", &script);
    std::env::set_var("LAI_FAKE_HELPER_LOG", tmp.join("helper-ops.log"));
    std::env::set_var("LAI_FAKE_HELPER_CALLS", tmp.join("helper-calls.jsonl"));
    fake
}

const PROPOSAL: &str = r#"{"kind": "semantic", "subject": "user", "predicate": "favorite_coffee",
    "object": "플랫화이트", "content": "사용자는 플랫화이트를 좋아한다.", "importance": 0.6,
    "tags": ["coffee"]}"#;

#[tokio::test(flavor = "multi_thread")]
async fn every_component_end_to_end_then_clean_shutdown_and_restart() {
    let tmp = short_tmp();
    helper_script(tmp.path());
    let fds_before = open_fds();

    let app = factory(tmp.path(), json!({})).await;
    let socket = app.settings.socket_path();
    let token = app.settings.token_path();
    assert!(socket.exists() && token.exists());
    let client = connect(&app, "LocalAIAssistant").await;

    // ---- health: every component reports in and is healthy
    let health = ok(&client, "system.health", json!({})).await;
    assert_eq!(health["status"], "ok", "{health}");
    let names: Vec<&str> = health["components"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    let expected = [
        "instance_lock",
        "database",
        "audit_marker",
        "settings",
        "resource_governor",
        "model_runtime",
        "browser",
        "screen",
        "keychain",
        "accounts",
        "logins",
        "ui_notifications",
        "scheduler",
        "automation",
        "ipc_server",
    ];
    assert_eq!(names, expected, "components in start order");
    assert!(health["components"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["healthy"] == true));

    // ---- model runtime and chat (the agent replies come from the same scripted model)
    let gguf = app.settings.models_dir().join("tiny.gguf");
    write_spec(
        &gguf,
        json!({"replies": ["반가워요.", call("current_time", json!({})),
                            final_answer("지금 시각을 알려드렸어요.")]}),
    );
    load(
        &client,
        "tiny.gguf",
        Some(params_with(
            json!({"context_length": 8192, "max_tokens": 512}),
        )),
    )
    .await;
    let reply = ok(&client, "chat.send", json!({"text": "안녕하세요"})).await;
    assert_eq!(reply["text"], "반가워요.");
    let session = reply["session_id"].clone();
    let worker_pid = status(&client).await["worker_pid"].as_i64();

    // ---- long-term memory
    let proposal: Value = serde_json::from_str(PROPOSAL).unwrap();
    let written = ok(&client, "memory.remember", json!({"proposal": proposal})).await;
    let memory_id = written["result"]["memory"]["uid"].clone();
    assert!(memory_id.is_string(), "{written}");
    let hits = ok(
        &client,
        "memory.search",
        json!({"query": {"text": "플랫화이트", "limit": 5}}),
    )
    .await;
    assert_eq!(hits["hits"][0]["memory"]["uid"], memory_id);

    // ---- an agent task with a tool call, streamed to the client
    let (events, handler) = recorder();
    let started = rpc_with(
        &client,
        "agent.run",
        json!({"goal": "지금 몇 시야?", "allowed_tools": ["current_time"]}),
        Some(60_000),
        Some(handler),
    )
    .await
    .unwrap();
    let task_id = started["task"]["id"].as_str().unwrap().to_string();
    let task = finish(&client, &task_id, &events).await;
    assert_eq!(task["status"], "succeeded", "{task}");
    assert_eq!(task["answer"], "지금 시각을 알려드렸어요.");

    // ---- screen engine through the native helper process
    ok(
        &client,
        "settings.update",
        json!({"values": {"screen.capture_enabled": true}}),
    )
    .await;
    let captured = ok(&client, "screen.capture_now", json!({})).await;
    assert!(
        captured.to_string().contains("Integration notes"),
        "{captured}"
    );
    ok(
        &client,
        "settings.update",
        json!({"values": {"screen.capture_enabled": false}}),
    )
    .await;

    // ---- automation through the same helper (status only: no side effect)
    let automation = ok(&client, "automation.status", json!({})).await;
    assert_eq!(automation["status"]["adapter_count"], 3);

    // ---- a scheduled reminder fires on time
    // A one-shot task waits while the Mac is on battery unless scheduler.run_on_battery is on;
    // turn it on so this test passes on an unplugged laptop (as in e2e_phase7.rs).
    ok(
        &client,
        "settings.update",
        json!({"values": {"scheduler.run_on_battery": true}}),
    )
    .await;
    let created = ok(
        &client,
        "scheduler.create",
        json!({
            "kind": "reminder", "name": "통합 알림", "enabled": true, "priority": 3,
            "arguments": {"title": "통합", "body": "알림 시험"},
            "trigger": {"run_at": Timestamp::now().plus_seconds(1.0).to_wire(),
                        "cron": null, "interval_seconds": null, "timezone": "Asia/Seoul"},
            "retry": {"max_attempts": 1, "backoff_seconds": 60},
            "max_runtime_seconds": 60, "expires_at": null, "idempotency_key": null,
        }),
    )
    .await;
    let scheduled = created["task"]["id"].as_str().unwrap().to_string();
    let c = &client;
    let id = scheduled.clone();
    wait_for(|| {
        let id = id.clone();
        async move {
            let runs = ok(c, "scheduler.runs", json!({"task_id": id, "limit": 5})).await;
            runs["runs"]
                .as_array()
                .is_some_and(|r| r.iter().any(|run| run["status"] == "succeeded"))
        }
    })
    .await;

    // ---- resources: the 15 GB cap and the Resource Governor in one snapshot
    let snapshot = ok(&client, "resources.snapshot", json!({})).await["snapshot"].clone();
    assert!(snapshot["budget_bytes"].as_i64().unwrap() <= 15 * GB);
    assert!(snapshot["governor"]["level"].is_string());
    let embeddings = ok(&client, "memory.embeddings_status", json!({})).await;
    assert!(embeddings["status"]["enabled"].is_boolean(), "{embeddings}");

    // ---- sleep and wake: the core keeps answering and stays healthy
    ok(&client, "system.power", json!({"event": "sleep"})).await;
    ok(&client, "system.power", json!({"event": "wake"})).await;
    let health = ok(&client, "system.health", json!({})).await;
    assert_eq!(health["status"], "ok");
    let again = ok(
        &client,
        "chat.send",
        json!({"text": "다시", "session_id": session}),
    )
    .await;
    assert!(again["text"].is_string());

    // ---- backup
    let backup = ok(&client, "storage.backup", json!({})).await;
    assert!(backup.to_string().contains("backup"), "{backup}");

    // ---- clean shutdown: nothing is left behind
    client.close().await;
    app.stop().await.unwrap();
    drop(app);
    wait_no_descendants().await;
    if let Some(pid) = worker_pid {
        assert!(!pid_alive(pid), "engine worker {pid} survived the shutdown");
    }
    assert!(!socket.exists(), "socket left behind");
    assert!(!token.exists(), "token left behind");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(sqlite_fds(), 0, "SQLite files still open: {:?}", open_fds());
    let fds_after = open_fds();
    assert!(
        fds_after.len() <= fds_before.len() + 2,
        "descriptors grew from {} to {}: {fds_after:?}",
        fds_before.len(),
        fds_after.len()
    );

    // ---- restart on the same data
    let app = factory(tmp.path(), json!({})).await;
    let client = connect(&app, "LocalAIAssistant").await;
    let history = ok(
        &client,
        "chat.history",
        json!({"session_id": session, "limit": 50}),
    )
    .await;
    let text = history.to_string();
    assert!(
        text.contains("안녕하세요") && text.contains("반가워요."),
        "{history}"
    );
    let got = ok(&client, "memory.get", json!({"uid": memory_id})).await;
    assert!(got.to_string().contains("플랫화이트"));
    let detail = ok(&client, "agent.get", json!({"task_id": task_id})).await;
    assert_eq!(detail["detail"]["task"]["status"], "succeeded", "{detail}");
    let listed = ok(&client, "scheduler.list", json!({})).await;
    assert!(listed.to_string().contains(&scheduled));
    client.close().await;
    app.stop().await.unwrap();
    drop(app);
    wait_no_descendants().await;
    assert_eq!(sqlite_fds(), 0);
}
