//! Agents and the Screen Engine (Phase 5 extension): `screen_read` end to end, through the real
//! core, a real helper process (the scripted stand-in `lai-infra-screen/tests/fake_helper.py`) and
//! the fake engine worker.
//!
//! Checked: capture off means no capture and no question; on, every task needs the user's grant;
//! the model gets the text as untrusted data; excluded apps are never read; and the text is never
//! stored (not in the task's steps, the archive or anywhere else in the database).

mod common;

use std::path::Path;

use serde_json::{json, Value};

use common::*;
use lai_infra_ipc::IpcClient;

const SECRET_TEXT: &str = "Invoice 4471 is due Friday";

async fn pending_approval(client: &IpcClient) -> Value {
    let c = client;
    wait_for(|| async move {
        !ok(c, "approvals.list", json!({})).await["approvals"]
            .as_array()
            .unwrap()
            .is_empty()
    })
    .await;
    ok(client, "approvals.list", json!({})).await["approvals"][0].clone()
}

async fn agent(client: &IpcClient, goal: &str) -> (String, Events) {
    let (events, handler) = recorder();
    let started = rpc_with(
        client,
        "agent.run",
        json!({"goal": goal, "allowed_tools": ["screen_read"]}),
        Some(120_000),
        Some(handler),
    )
    .await
    .unwrap();
    (started["task"]["id"].as_str().unwrap().to_string(), events)
}

fn script_model(path: &Path, prompts: &Path) {
    write_spec(
        path,
        json!({"replies": [
            call("screen_read", json!({})),
            final_answer("화면을 요약했어요."),
        ], "prompt_log": prompts.display().to_string()}),
    );
}

/// Every text value in every table of the database.
async fn all_stored_text(app: &lai_core::app::CoreApplication) -> Vec<String> {
    app.database
        .run_raw(|conn| {
            let tables: Vec<String> = {
                let mut stmt =
                    conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?;
                let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                rows.collect::<Result<_, _>>()?
            };
            let mut out = Vec::new();
            for table in tables {
                let mut stmt = conn.prepare(&format!("SELECT * FROM \"{table}\""))?;
                let columns = stmt.column_count();
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    for i in 0..columns {
                        if let Ok(rusqlite::types::ValueRef::Text(t)) = row.get_ref(i) {
                            out.push(String::from_utf8_lossy(t).into_owned());
                        }
                    }
                }
            }
            Ok(out)
        })
        .await
        .unwrap()
        .unwrap()
}

fn prompts_seen(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_read_the_screen_only_with_consent_and_never_store_it() {
    let tmp = short_tmp();
    let fake = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../lai-infra-screen/tests/fake_helper.py")
        .canonicalize()
        .unwrap();
    let script = tmp.path().join("script.json");
    let log = tmp.path().join("helper-ops.log");
    let notes = json!({"bundle_id": "com.apple.Notes", "name": "Notes", "pid": 9});
    let passwords = json!({"bundle_id": "com.apple.Passwords", "name": "Passwords", "pid": 10});
    std::fs::write(
        &script,
        json!({
            "frontmost": [notes, passwords],
            "frames": [{"frontmost": notes, "hash": "00000000000000ff", "text": SECRET_TEXT}],
        })
        .to_string(),
    )
    .unwrap();
    std::env::set_var("LAI_NATIVE_HELPER", &fake);
    std::env::set_var("LAI_FAKE_HELPER_SCRIPT", &script);
    std::env::set_var("LAI_FAKE_HELPER_LOG", &log);

    let app = factory(tmp.path(), json!({})).await;
    let client = connect(&app, "LocalAIAssistant").await;
    let gguf = app.settings.models_dir().join("tiny.gguf");
    let prompts = tmp.path().join("prompts.jsonl");
    let params = || {
        Some(params_with(
            json!({"context_length": 8192, "max_tokens": 512}),
        ))
    };
    script_model(&gguf, &prompts);
    load(&client, "tiny.gguf", params()).await;

    // ---- capture off (the default): the tool fails at once, nothing is asked or captured
    let (task_id, events) = agent(&client, "지금 화면 요약해줘").await;
    let task = finish(&client, &task_id, &events).await;
    let detail = ok(&client, "agent.get", json!({"task_id": task_id})).await;
    let step = detail["detail"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["tool"] == "screen_read")
        .cloned()
        .unwrap_or_else(|| panic!("{detail}"));
    assert_eq!(step["error_code"], "PERMISSION_DENIED", "{task}");
    assert!(ok(&client, "approvals.list", json!({})).await["approvals"]
        .as_array()
        .unwrap()
        .is_empty());
    let ops = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(!ops.lines().any(|l| l == "capture"), "{ops}");

    // ---- on: the task asks the user, then the model gets the text as untrusted data
    ok(
        &client,
        "settings.update",
        json!({"values": {"screen.capture_enabled": true, "screen.capture_interval_seconds": 0}}),
    )
    .await;
    ok(&client, "model.unload", json!({})).await;
    script_model(&gguf, &prompts);
    load(&client, "tiny.gguf", params()).await;
    let (task_id, events) = agent(&client, "지금 화면 요약해줘").await;
    let approval = pending_approval(&client).await;
    assert_eq!(approval["capability"], "screen.capture", "{approval}");
    assert_eq!(approval["resource"], "screen");
    assert!(
        !approval.to_string().contains(SECRET_TEXT),
        "nothing is read before the yes"
    );
    ok(
        &client,
        "approvals.decide",
        json!({"approval_id": approval["id"], "allow": true, "scope": "once"}),
    )
    .await;
    let task = finish(&client, &task_id, &events).await;
    assert_eq!(task["status"], "succeeded", "{task}");
    assert_eq!(task["tainted"], true, "screen text is untrusted");
    let seen = prompts_seen(&prompts);
    assert!(seen.contains(SECRET_TEXT), "the model got the screen text");
    assert!(seen.contains("trust=\\\"untrusted\\\""), "{seen}");
    // Memory only: no table holds the screen text, the steps keep a placeholder.
    let stored = all_stored_text(&app).await;
    assert!(
        stored.iter().all(|t| !t.contains(SECRET_TEXT)),
        "screen text was written to the database"
    );
    assert!(stored.iter().any(|t| t.contains("[not stored: ")));
    // Retention 0: the capture's text is gone once it was used.
    let status = ok(&client, "screen.status", json!({})).await["status"].clone();
    assert_eq!(status["history"], 0, "{status}");

    // ---- a "once" grant covered that task only; an excluded app in front is never read
    ok(&client, "model.unload", json!({})).await;
    script_model(&gguf, &prompts);
    load(&client, "tiny.gguf", params()).await;
    let captures_before = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .filter(|l| *l == "capture")
        .count();
    let (task_id, events) = agent(&client, "화면 다시 봐줘").await;
    let approval = pending_approval(&client).await;
    ok(
        &client,
        "approvals.decide",
        json!({"approval_id": approval["id"], "allow": true, "scope": "once"}),
    )
    .await;
    finish(&client, &task_id, &events).await;
    let detail = ok(&client, "agent.get", json!({"task_id": task_id})).await;
    assert!(
        detail.to_string().contains("excluded from screen capture"),
        "{detail}"
    );
    let captures_after = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .filter(|l| *l == "capture")
        .count();
    assert_eq!(
        captures_before, captures_after,
        "an excluded app was captured"
    );

    client.close().await;
    app.stop().await.unwrap();
}
