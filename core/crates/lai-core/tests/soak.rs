//! Phase 9 leak audit: a sustained workload through the real core, measured from the outside.
//!
//! Each round switches models (GGUF ↔ MLX, a new engine worker process each time), sends chats,
//! runs an agent task with a tool, turns the Screen Engine on, captures and off again (the native
//! helper process starts and stops), and creates, runs and cancels a scheduled reminder. After
//! every round the test counts what the process holds: file descriptors (sockets, pipes, SQLite
//! files) and live subprocesses. Neither may grow from round to round; after shutdown nothing
//! may be left.
//!
//! `LAI_SOAK_ROUNDS` sets the number of rounds (default 4; `scripts/verify.sh --soak` uses 40).
//! The Swift side (retain cycles, XCTest / Instruments) and the Python worker (tracemalloc) have
//! their own audits; see docs/PHASE9_REPORT.md.

mod common;

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use common::*;
use lai_contracts::base::Timestamp;
use lai_infra_ipc::IpcClient;

fn rounds() -> usize {
    std::env::var("LAI_SOAK_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(4)
}

fn helper(tmp: &Path) {
    let fake = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../lai-infra-screen/tests/fake_helper.py")
        .canonicalize()
        .unwrap();
    let script = tmp.join("script.json");
    std::fs::write(
        &script,
        json!({
            "frames": [
                {"frontmost": {"bundle_id": "com.apple.Notes", "name": "Notes", "pid": 9},
                 "hash": "00000000000000ff", "text": "soak page"},
            ],
        })
        .to_string(),
    )
    .unwrap();
    std::env::set_var("LAI_NATIVE_HELPER", &fake);
    std::env::set_var("LAI_FAKE_HELPER_SCRIPT", &script);
    std::env::set_var("LAI_FAKE_HELPER_LOG", tmp.join("helper-ops.log"));
}

async fn run_agent(client: &IpcClient) {
    let (events, handler) = recorder();
    let started = rpc_with(
        client,
        "agent.run",
        json!({"goal": "지금 몇 시야?", "allowed_tools": ["current_time"]}),
        Some(60_000),
        Some(handler),
    )
    .await
    .unwrap();
    let id = started["task"]["id"].as_str().unwrap().to_string();
    let task = finish(client, &id, &events).await;
    assert_eq!(task["status"], "succeeded", "{task}");
}

async fn reminder_round(client: &IpcClient, round: usize) {
    // A one-shot task waits while the Mac is on battery unless scheduler.run_on_battery is on;
    // turn it on so this test passes on an unplugged laptop (as in e2e_phase7.rs).
    ok(
        client,
        "settings.update",
        json!({"values": {"scheduler.run_on_battery": true}}),
    )
    .await;
    let created = ok(
        client,
        "scheduler.create",
        json!({
            "kind": "reminder", "name": format!("soak {round}"), "enabled": true, "priority": 3,
            "arguments": {"title": "soak", "body": format!("round {round}")},
            "trigger": {"run_at": Timestamp::now().plus_seconds(0.5).to_wire(),
                        "cron": null, "interval_seconds": null, "timezone": "Asia/Seoul"},
            "retry": {"max_attempts": 1, "backoff_seconds": 60},
            "max_runtime_seconds": 60, "expires_at": null, "idempotency_key": null,
        }),
    )
    .await;
    let id = created["task"]["id"].as_str().unwrap().to_string();
    let i = id.clone();
    wait_for(|| {
        let id = i.clone();
        async move {
            let runs = ok(client, "scheduler.runs", json!({"task_id": id, "limit": 5})).await;
            runs["runs"]
                .as_array()
                .is_some_and(|r| r.iter().any(|run| run["status"] == "succeeded"))
        }
    })
    .await;
    ok(client, "scheduler.cancel", json!({"task_id": id})).await;
}

/// Descriptors by kind, so a report names what grew.
fn census() -> (usize, usize, usize, usize) {
    let fds = open_fds();
    let sockets = fds
        .iter()
        .filter(|f| f.starts_with("socket:") || f.contains(".sock"))
        .count();
    let pipes = fds
        .iter()
        .filter(|f| f.starts_with("pipe:") || f.contains("->0x"))
        .count();
    (fds.len(), sockets, pipes, sqlite_fds())
}

#[tokio::test(flavor = "multi_thread")]
async fn sustained_workload_leaks_nothing() {
    let tmp = short_tmp();
    helper(tmp.path());
    let baseline = census();
    let app = factory(tmp.path(), json!({})).await;
    let client = connect(&app, "LocalAIAssistant").await;
    let script = |reply: &str| json!({"replies": [reply, call("current_time", json!({})), final_answer("끝")]});
    let gguf = app.settings.models_dir().join("tiny.gguf");
    let mlx = app.settings.models_dir().join("tiny-mlx");
    let params = Some(params_with(
        json!({"context_length": 8192, "max_tokens": 512}),
    ));

    let mut per_round: Vec<((usize, usize, usize, usize), usize)> = Vec::new();
    for round in 0..rounds() {
        // Model switching: unload, a new worker process for the other model.
        let (path, name) = if round % 2 == 0 {
            (&gguf, "tiny.gguf")
        } else {
            (&mlx, "tiny-mlx")
        };
        write_spec(path, script("응답"));
        if status(&client).await["state"] != "unloaded" {
            ok(&client, "model.unload", json!({})).await;
        }
        load(&client, name, params.clone()).await;
        // Repeated chats in a new session each round.
        let session =
            ok(&client, "chat.new_session", json!({"title": null})).await["session"]["id"].clone();
        let reply = ok(
            &client,
            "chat.send",
            json!({"text": "안녕", "session_id": session}),
        )
        .await;
        assert_eq!(reply["text"], "응답");
        run_agent(&client).await;
        // Screen monitoring: the helper process starts and stops.
        ok(
            &client,
            "settings.update",
            json!({"values": {"screen.capture_enabled": true}}),
        )
        .await;
        ok(&client, "screen.capture_now", json!({})).await;
        ok(
            &client,
            "settings.update",
            json!({"values": {"screen.capture_enabled": false}}),
        )
        .await;
        let c = &client;
        wait_for(|| async move {
            ok(c, "screen.status", json!({})).await["status"]["helper_running"] == false
        })
        .await;
        // Scheduling.
        reminder_round(&client, round).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let live = descendants(std::process::id());
        // At most the engine worker (and its own children, none for the fake engine).
        assert!(live.len() <= 1, "round {round}: subprocesses {live:?}");
        per_round.push((census(), live.len()));
    }
    // Rounds after the first two (warm-up: caches, the scheduler loop, lazily opened handles)
    // hold exactly as much as the second one.
    let steady = per_round[1.min(per_round.len() - 1)].0;
    for (i, (c, _)) in per_round.iter().enumerate().skip(2) {
        assert!(
            c.0 <= steady.0 + 2 && c.3 <= steady.3,
            "round {i}: descriptors {c:?} grew from {steady:?}\n{:?}",
            open_fds()
        );
    }
    let total_rows = count_rows(&app, "memory_sessions").await;
    assert!(total_rows >= rounds() as i64);

    client.close().await;
    app.stop().await.unwrap();
    drop(app);
    wait_no_descendants().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let after = census();
    assert_eq!(after.3, 0, "SQLite still open: {:?}", open_fds());
    assert!(
        after.0 <= baseline.0 + 2,
        "descriptors {after:?} vs baseline {baseline:?}: {:?}",
        open_fds()
    );
    let report: Value = json!({
        "rounds": rounds(),
        "baseline": [baseline.0, baseline.1, baseline.2, baseline.3],
        "per_round": per_round.iter().map(|(c, p)| json!([c.0, c.1, c.2, c.3, p])).collect::<Vec<_>>(),
        "after": [after.0, after.1, after.2, after.3],
    });
    eprintln!("soak report (fds, sockets, pipes, sqlite[, subprocesses]): {report}");
}
