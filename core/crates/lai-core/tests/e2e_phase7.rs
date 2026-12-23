//! Phase 7 through the real core: `scheduler.*` (5) and `automation.*` (3) over the real socket,
//! a real helper *process* (the scripted stand-in `lai-infra-screen/tests/fake_helper.py`), a
//! reminder that runs on time, pause/resume/cancel, sleep/wake, and the audit trail.
//!
//! One test function: the helper is configured through the process environment, which the core
//! reads when it is built.

mod common;

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use common::*;
use lai_contracts::base::Timestamp;
use lai_infra_ipc::IpcClient;

fn future(seconds: f64) -> String {
    Timestamp::now().plus_seconds(seconds).to_wire()
}

async fn task_by_id(client: &IpcClient, id: &str) -> Value {
    let listed = ok(client, "scheduler.list", json!({})).await;
    listed["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id)
        .cloned()
        .unwrap_or(Value::Null)
}

async fn runs_for(client: &IpcClient, id: &str) -> Vec<Value> {
    let runs = ok(
        client,
        "scheduler.runs",
        json!({"task_id": id, "limit": 20}),
    )
    .await;
    runs["runs"].as_array().cloned().unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn phase7_scheduler_and_automation_end_to_end() {
    let tmp = short_tmp();
    let fake = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../lai-infra-screen/tests/fake_helper.py")
        .canonicalize()
        .unwrap();
    let script = tmp.path().join("script.json");
    let log = tmp.path().join("helper-ops.log");
    let calls = tmp.path().join("helper-calls.jsonl");
    std::fs::write(
        &script,
        json!({
            // The user is active for the first status check, then idle.
            "idle_seconds": [0.5, 10.0],
            "automation_permissions": {"accessibility": false, "automation_targets": []},
        })
        .to_string(),
    )
    .unwrap();
    std::env::set_var("LAI_NATIVE_HELPER", &fake);
    std::env::set_var("LAI_FAKE_HELPER_SCRIPT", &script);
    std::env::set_var("LAI_FAKE_HELPER_LOG", &log);
    std::env::set_var("LAI_FAKE_HELPER_CALLS", &calls);

    let app = factory(tmp.path(), json!({})).await;
    let client = connect(&app, "LocalAIAssistant").await;

    // ---- automation.adapters: exactly the three allowlisted actions
    let listed = ok(&client, "automation.adapters", json!({})).await;
    let adapters = listed["adapters"].as_array().unwrap();
    let ids: Vec<&str> = adapters.iter().map(|a| a["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["open_app", "create_note", "run_shortcut"]);
    assert!(adapters.iter().all(|a| a["side_effect"] == true));
    assert!(adapters
        .iter()
        .all(|a| a["arguments_schema"]["type"] == "object"));

    // ---- automation.status: the helper starts lazily; the user is active
    let status = ok(&client, "automation.status", json!({})).await["status"].clone();
    assert_eq!(status["available"], true);
    assert_eq!(status["executable"], json!(fake.display().to_string()));
    assert_eq!(status["helper_running"], true);
    assert_eq!(status["idle_seconds"], 0.5);
    assert_eq!(status["user_active"], true);
    assert_eq!(status["adapter_count"], 3);
    assert_eq!(status["shortcuts"].as_array().unwrap().len(), 2);
    assert_eq!(status["apps"][0]["bundle_id"], "com.apple.Notes");
    assert_eq!(
        status["permission_state"],
        json!({"accessibility": false, "automation_targets": []})
    );

    // ---- automation.request_permission: valid target, invalid target
    let state = ok(
        &client,
        "automation.request_permission",
        json!({"target": "com.apple.Notes"}),
    )
    .await;
    assert_eq!(
        state["state"]["automation_targets"],
        json!(["com.apple.Notes"])
    );
    let err = remote(
        rpc(
            &client,
            "automation.request_permission",
            json!({"target": "bad target; rm -rf ~"}),
        )
        .await,
    );
    assert_eq!(code(&err), "VALIDATION_FAILED");

    // ---- the user stopped: status reports idle and not active
    let status = ok(&client, "automation.status", json!({})).await["status"].clone();
    assert_eq!(status["idle_seconds"], 10.0);
    assert_eq!(status["user_active"], false);
    assert_eq!(status["paused_for_user"], false);
    assert_eq!(
        status["permission_state"]["automation_targets"],
        json!(["com.apple.Notes"])
    );

    // ---- scheduler.list: empty with the allowlisted kinds
    let listed = ok(&client, "scheduler.list", json!({})).await;
    assert_eq!(listed["tasks"], json!([]));
    let kinds: Vec<&str> = listed["kinds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k["id"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["agent_goal", "backup", "reminder"]);

    // A one-shot task waits while the Mac is on battery unless scheduler.run_on_battery is on;
    // turn it on so this test passes on an unplugged laptop (the power gate itself is covered in
    // lai-application/tests/test_scheduler.rs).
    rpc(
        &client,
        "settings.update",
        json!({"values": {"scheduler.run_on_battery": true}}),
    )
    .await
    .expect("settings.update scheduler.run_on_battery");

    // ---- scheduler.create: validation, allowlist, idempotency
    let err = remote(
        rpc(
            &client,
            "scheduler.create",
            json!({
                "name": "shell", "kind": "shell",
                "trigger": {"interval_seconds": 60},
                "arguments": {"command": "rm -rf ~"}
            }),
        )
        .await,
    );
    assert_eq!(code(&err), "VALIDATION_FAILED");
    let err = remote(
        rpc(
            &client,
            "scheduler.create",
            json!({
                "name": "past", "kind": "reminder",
                "trigger": {"run_at": "2020-01-01T00:00:00Z"},
                "arguments": {"title": "x"}
            }),
        )
        .await,
    );
    assert_eq!(code(&err), "VALIDATION_FAILED");

    let reminder = ok(
        &client,
        "scheduler.create",
        json!({
            "name": "물 마시기 알림", "kind": "reminder",
            "trigger": {"run_at": future(0.4)},
            "arguments": {"title": "물 마시기", "body": "본문은 감사에 남지 않는다"}
        }),
    )
    .await["task"]
        .clone();
    let reminder_id = reminder["id"].as_str().unwrap().to_string();
    assert_eq!(reminder["status"], "scheduled");
    assert_eq!(reminder["paused"], false);
    assert_eq!(reminder["spec"]["retry"]["max_attempts"], 3);

    let backup = ok(
        &client,
        "scheduler.create",
        json!({
            "name": "매일 백업", "kind": "backup",
            "trigger": {"cron": "0 7 * * *", "timezone": "Asia/Seoul"},
            "arguments": {},
            "idempotency_key": "daily-backup"
        }),
    )
    .await["task"]
        .clone();
    let backup_id = backup["id"].as_str().unwrap().to_string();
    assert_eq!(backup["status"], "scheduled");
    let err = remote(
        rpc(
            &client,
            "scheduler.create",
            json!({
                "name": "중복", "kind": "backup",
                "trigger": {"interval_seconds": 3600},
                "arguments": {},
                "idempotency_key": "daily-backup"
            }),
        )
        .await,
    );
    assert_eq!(code(&err), "CONFLICT");

    // ---- scheduler.update: pause, resume, rename
    let paused = ok(
        &client,
        "scheduler.update",
        json!({"task_id": backup_id, "paused": true}),
    )
    .await["task"]
        .clone();
    assert_eq!(paused["status"], "paused");
    assert_eq!(paused["paused"], true);
    assert_eq!(paused["spec"]["enabled"], false);
    let resumed = ok(
        &client,
        "scheduler.update",
        json!({"task_id": backup_id, "paused": false, "name": "아침 백업", "priority": 4}),
    )
    .await["task"]
        .clone();
    assert_eq!(resumed["status"], "scheduled");
    assert_eq!(resumed["paused"], false);
    assert_eq!(resumed["spec"]["name"], "아침 백업");
    assert_eq!(resumed["spec"]["priority"], 4);
    let err = remote(
        rpc(
            &client,
            "scheduler.update",
            json!({"task_id": backup_id, "enabled": false, "paused": false}),
        )
        .await,
    );
    assert_eq!(code(&err), "VALIDATION_FAILED");

    // ---- the reminder runs on time, exactly once, and notifies
    let mut ran = false;
    for _ in 0..100 {
        let runs = runs_for(&client, &reminder_id).await;
        if runs.first().is_some_and(|r| r["status"] == "succeeded") {
            ran = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        ran,
        "the reminder did not run: {:?}",
        runs_for(&client, &reminder_id).await
    );
    let runs = runs_for(&client, &reminder_id).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["attempt"], 1);
    assert_eq!(runs[0]["result"]["notified"], true);
    assert_eq!(runs[0]["result"]["title"], "물 마시기");
    let done = task_by_id(&client, &reminder_id).await;
    assert_eq!(done["status"], "succeeded");
    assert_eq!(done["run_count"], 1);
    assert_eq!(done["next_run_at"], Value::Null);
    // the slot stays claimed after it finished
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        runs_for(&client, &reminder_id).await.len(),
        1,
        "no duplicate run"
    );

    // ---- sleep holds runs; wake runs the missed slot once
    let asleep = ok(
        &client,
        "scheduler.create",
        json!({
            "name": "잠든 동안", "kind": "reminder",
            "trigger": {"run_at": future(0.2)},
            "arguments": {"title": "깨어서 실행"}
        }),
    )
    .await["task"]
        .clone();
    let asleep_id = asleep["id"].as_str().unwrap().to_string();
    ok(&client, "system.power", json!({"event": "sleep"})).await;
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert!(
        runs_for(&client, &asleep_id).await.is_empty(),
        "a run started while the system slept"
    );
    ok(&client, "system.power", json!({"event": "wake"})).await;
    let mut woke = false;
    for _ in 0..100 {
        let runs = runs_for(&client, &asleep_id).await;
        if runs.first().is_some_and(|r| r["status"] == "succeeded") {
            woke = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(woke, "the held reminder did not run after wake");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        runs_for(&client, &asleep_id).await.len(),
        1,
        "wake never duplicates a slot"
    );

    // ---- scheduler.cancel: the task is cancelled and never runs
    let cancelled =
        ok(&client, "scheduler.cancel", json!({"task_id": backup_id})).await["task"].clone();
    assert_eq!(cancelled["status"], "cancelled");
    assert_eq!(cancelled["next_run_at"], Value::Null);
    let err = remote(
        rpc(
            &client,
            "scheduler.update",
            json!({"task_id": backup_id, "name": "x"}),
        )
        .await,
    );
    assert_eq!(code(&err), "CONFLICT");
    let err = remote(
        rpc(
            &client,
            "scheduler.cancel",
            json!({"task_id": "00000000-0000-4000-8000-000000000000"}),
        )
        .await,
    );
    assert_eq!(code(&err), "NOT_FOUND");

    // ---- runs list (all tasks) and audit
    let all_runs = ok(&client, "scheduler.runs", json!({"limit": 50})).await;
    assert_eq!(all_runs["runs"].as_array().unwrap().len(), 2);
    let types = audit_types(&app).await;
    for t in [
        "scheduler.create",
        "scheduler.update",
        "scheduler.cancel",
        "scheduler.run",
    ] {
        assert!(types.iter().any(|x| x == t), "{t} missing in {types:?}");
    }
    assert!(types.iter().any(|x| x == "automation.permission_requested"));
    // No reminder body and no argument text in the audit log.
    let details: Vec<String> = app
        .database
        .run_raw(|conn| {
            let mut stmt = conn.prepare("SELECT details_json FROM audit_log")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect()
        })
        .await
        .unwrap()
        .unwrap();
    let joined = details.join("\n");
    assert!(!joined.contains("본문은 감사에 남지 않는다"), "{joined}");
    assert!(!joined.contains("bad target"), "{joined}");

    // The helper only ever saw the automation allowlist ops (no script execution op).
    let ops = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        ops.lines().all(|l| l == "hello"
            || l == "shutdown"
            || l == "activity.idle_seconds"
            || l.starts_with("automation.")
            || l.starts_with("pid ")
            || l.starts_with("child ")),
        "{ops}"
    );
    let calls_text = std::fs::read_to_string(&calls).unwrap_or_default();
    assert!(calls_text.contains("automation.request_permission"));
    assert!(!calls_text.contains("script"));

    drop(client);
    app.stop().await.unwrap();
}
