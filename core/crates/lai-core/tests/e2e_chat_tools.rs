//! Tools in chat and the AI engine power switch, end to end: the real core over real IPC, the
//! engine worker running the scripted fake engine. The scripted replies stand in for the model:
//! first the router's decision (`{"use_tools": …}`), then the agent's steps, then the chat reply.
//!
//! Needs a Python 3.12+ interpreter (`LAI_TEST_PYTHON`, default `python3`).

mod common;

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{json, Value};

use common::*;
use lai_core::app::CoreApplication;

fn gguf_path(app: &CoreApplication) -> PathBuf {
    app.settings.models_dir().join("tiny.gguf")
}

fn params() -> Value {
    params_with(json!({"context_length": 8192, "max_tokens": 256}))
}

async fn set(client: &lai_infra_ipc::IpcClient, key: &str, value: Value) {
    ok(client, "settings.update", json!({"values": {key: value}})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_uses_tools_with_steps_on_the_request_and_cites_results() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    let log = tmp.path().join("prompts.jsonl");
    write_spec(
        &gguf_path(&app),
        json!({"replies": [
            r#"{"use_tools": true}"#,
            call("calculator", json!({"expression": "12*(3+4)"})),
            final_answer("계산 결과는 84"),
            "12×(3+4)는 84입니다.",
        ], "prompt_log": log.display().to_string()}),
    );
    let client = connect(&app, "chat").await;
    set(&client, "chat.tools_enabled", json!(true)).await;
    load(&client, "tiny.gguf", Some(params())).await;

    let (events, handler) = recorder();
    let reply = rpc_with(
        &client,
        "chat.send",
        json!({"text": "12 곱하기 (3 더하기 4)는?"}),
        Some(120_000),
        Some(handler),
    )
    .await
    .unwrap();
    assert_eq!(reply["text"], "12×(3+4)는 84입니다.");
    let task_id = reply["tool_task_id"]
        .as_str()
        .expect("tool task id")
        .to_string();

    // The agent's steps arrived on the chat request itself, so the app can show them inline.
    let events = events.lock().unwrap().clone();
    let steps: Vec<&Value> = events
        .iter()
        .filter(|e| e["type"] == "agent.step" && e["payload"]["task_id"] == task_id.as_str())
        .collect();
    assert!(
        steps
            .iter()
            .any(|s| s["payload"]["detail"]["tool"] == "calculator"),
        "{events:?}"
    );
    let task = ok(&client, "agent.get", json!({"task_id": task_id})).await;
    assert_eq!(task["detail"]["task"]["status"], "succeeded", "{task}");

    // The reply was written with the tool results in front of the model …
    let prompts = prompts(&log);
    let last = prompts.last().unwrap().join("\n");
    assert!(last.contains("<tool_results"), "{last}");
    assert!(last.contains("84"), "{last}");
    // … while the history keeps only what the user wrote.
    let history = ok(
        &client,
        "chat.history",
        json!({"session_id": reply["session_id"], "limit": 10}),
    )
    .await;
    let user: Vec<&Value> = history["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .collect();
    assert_eq!(user.len(), 1);
    assert_eq!(user[0]["content"], "12 곱하기 (3 더하기 4)는?");

    client.close().await;
    app.stop().await.unwrap();
}

/// The model believed its own earlier reply ("already connected") and called no tool.
#[tokio::test(flavor = "multi_thread")]
async fn asking_to_connect_an_account_opens_the_box_every_time_without_the_model() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    let log = tmp.path().join("prompts.jsonl");
    write_spec(
        &gguf_path(&app),
        json!({"replies": ["깃허브 계정이 이미 연결되어 있습니다."], "prompt_log": log.display().to_string()}),
    );
    let client = connect(&app, "chat").await;
    set(&client, "chat.tools_enabled", json!(true)).await;
    load(&client, "tiny.gguf", Some(params())).await;
    let first = ok(
        &client,
        "chat.send",
        json!({"text": "안녕", "use_tools": false}),
    )
    .await;
    let asked = prompts(&log).len();
    for _ in 0..2 {
        let (events, handler) = recorder();
        let reply = rpc_with(
            &client,
            "chat.send",
            json!({"text": "내 깃허브 계정 연결해줘", "session_id": first["session_id"]}),
            Some(120_000),
            Some(handler),
        )
        .await
        .unwrap();
        assert!(
            reply["text"]
                .as_str()
                .unwrap()
                .contains("GitHub 로그인 상자를 열었습니다"),
            "{reply}"
        );
        let events = events.lock().unwrap().clone();
        // The app keeps the arguments of the started step and opens the box when it completes.
        let step = |status: &str| {
            events.iter().map(|e| &e["payload"]).find(|s| {
                s["phase"] == "execute"
                    && s["status"] == status
                    && s["detail"]["tool"] == "connect_account"
            })
        };
        let started = step("started").unwrap_or_else(|| panic!("{events:?}"));
        assert_eq!(started["detail"]["arguments"]["site"], "GitHub");
        assert!(step("completed").is_some(), "{events:?}");
        assert!(
            events.iter().any(|e| e["type"] == "chat.delta"),
            "{events:?}"
        );
    }
    assert_eq!(prompts(&log).len(), asked, "the model was asked");
    let history = ok(
        &client,
        "chat.history",
        json!({"session_id": first["session_id"], "limit": 10}),
    )
    .await;
    assert_eq!(history["messages"].as_array().unwrap().len(), 6);

    client.close().await;
    app.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_without_tools_when_the_router_says_no_or_the_message_opts_out() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    write_spec(
        &gguf_path(&app),
        json!({"replies": [r#"{"use_tools": false}"#, "안녕하세요!", "또 만나요."]}),
    );
    let client = connect(&app, "chat").await;
    set(&client, "chat.tools_enabled", json!(true)).await;
    load(&client, "tiny.gguf", Some(params())).await;

    let reply = ok(&client, "chat.send", json!({"text": "안녕"})).await;
    assert_eq!(reply["text"], "안녕하세요!");
    assert!(
        reply.get("tool_task_id").is_none_or(Value::is_null),
        "{reply}"
    );
    // `use_tools: false` skips the router: the next scripted reply is the chat reply itself.
    let reply = ok(
        &client,
        "chat.send",
        json!({"text": "잘 가", "use_tools": false}),
    )
    .await;
    assert_eq!(reply["text"], "또 만나요.");
    let listing = ok(&client, "agent.list", json!({"limit": 10})).await;
    assert!(listing["tasks"].as_array().unwrap().is_empty(), "{listing}");

    client.close().await;
    app.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn web_settings_status_and_key_validation() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    let client = connect(&app, "settings").await;
    let status = ok(&client, "web.status", json!({})).await;
    assert_eq!(status["enabled"], true);
    assert_eq!(status["provider"], "wikipedia");
    assert_eq!(status["brave_key_saved"], false);
    set(&client, "web.search_enabled", json!(false)).await;
    assert_eq!(ok(&client, "web.status", json!({})).await["enabled"], false);
    let err = remote(
        rpc(
            &client,
            "web.set_key",
            json!({"provider": "google", "key": "x"}),
        )
        .await,
    );
    assert_eq!(code(&err), "VALIDATION_FAILED", "{err:?}");
    client.close().await;
    app.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn engine_off_stops_everything_stays_off_and_turns_back_on() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    write_spec(&gguf_path(&app), json!({"reply": "켜져 있어요"}));
    let client = connect(&app, "power").await;
    let (model, loaded) = load(&client, "tiny.gguf", Some(params())).await;
    assert_eq!(loaded["state"], "ready");
    let pid = loaded["worker_pid"].as_i64().expect("worker pid");
    assert!(pid_alive(pid));
    // Load this model when the core starts, so a restart would bring it back if "off" did not stick.
    set(&client, "model.load_on_startup", json!(true)).await;
    set(&client, "model.default_id", model["id"].clone()).await;

    set(&client, "engine.enabled", json!(false)).await;
    wait_for(|| async { !pid_alive(pid) }).await;
    // The process is gone a moment before the core has noted it.
    wait_for(|| state_is(&client, "unloaded")).await;
    let off = status(&client).await;
    assert!(off["model"].is_null(), "{off}");
    assert!(off["worker_pid"].is_null(), "{off}");

    // Nothing brings the model back: chat, an explicit load, the agent.
    let err = remote(rpc(&client, "chat.send", json!({"text": "안녕"})).await);
    assert_eq!(code(&err), "SUSPENDED", "{err:?}");
    assert_eq!(err.payload.details["reason"], "engine_off", "{err:?}");
    let err = remote(
        rpc_with(
            &client,
            "model.load",
            json!({"model_id": model["id"], "params": params()}),
            Some(30_000),
            None,
        )
        .await,
    );
    assert_eq!(code(&err), "SUSPENDED", "{err:?}");
    assert_eq!(err.payload.details["reason"], "engine_off", "{err:?}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(status(&client).await["model"].is_null());
    let audit = audit_types(&app).await;
    assert!(audit.iter().any(|t| t == "engine.off"), "{audit:?}");

    // Still off after a restart, even with "load on startup".
    client.close().await;
    app.stop().await.unwrap();
    let app = start(make_settings(
        tmp.path(),
        json!({"models": {"auto_restart_on_crash": true}}),
    ))
    .await;
    let client = connect(&app, "power-again").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let after = status(&client).await;
    assert!(after["model"].is_null(), "{after}");
    let values = ok(&client, "settings.get", json!({"keys": ["engine.enabled"]})).await;
    assert_eq!(values["values"]["engine.enabled"], false, "{values}");

    // One switch turns it back on: the default model loads again and chat works.
    set(&client, "engine.enabled", json!(true)).await;
    wait_for(|| state_is(&client, "ready")).await;
    let reply = ok(&client, "chat.send", json!({"text": "안녕"})).await;
    assert_eq!(reply["text"], "켜져 있어요");
    let audit = audit_types(&app).await;
    assert!(audit.iter().any(|t| t == "engine.on"), "{audit:?}");
    client.close().await;
    app.stop().await.unwrap();
}
