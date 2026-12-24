//! Phase 3 end to end with the real Qwen3.5-9B Q5_K_M GGUF (port of Python
//! `tests/integration/test_phase3_real_model.py`): llama.cpp in the real engine worker, a few
//! minutes and ~7 GB of memory. The model file is only read; the core under test uses its own
//! temporary data folder.
//!
//!     LAI_REAL_MODEL=1 cargo test -p lai-core --test real_model -- --ignored --nocapture
//!
//! The worker must have the real engines (`LAI_ENGINE_PYTHON` pointing at the project's venv), and
//! `LAI_ENGINES_FAKE` must not be set.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use lai_contracts::ipc::ClientMessage;
use lai_core::app::CoreApplication;
use lai_infra_ipc::client::expect;
use lai_infra_ipc::{read_token_file, ConnectOptions, IpcClient};
use lai_infrastructure::load_settings_with_env;

const LONG: &str = "이번 분기 프로젝트 일정은 기획, 디자인, 개발, 테스트 순서로 진행되고, 각 단계마다 검토 회의를 연다. 예산은 지난 분기보다 조금 늘었고, 외주 비용과 장비 구입 비용이 포함되어 있다. ";

fn model_path() -> PathBuf {
    lai_platform::home_dir()
        .join("Library/Application Support/LocalAIAssistant/models/Qwen3.5-9B-Q5_K_M.gguf")
}

fn params() -> Value {
    json!({"temperature": 0.2, "top_p": 0.9, "top_k": 40, "context_length": 16384, "max_tokens": 160})
}

fn log(parts: std::fmt::Arguments) {
    println!("[real-qwen] {parts}");
}

async fn start(tmp: &Path) -> Arc<CoreApplication> {
    #[cfg(not(target_os = "macos"))]
    std::env::set_var(lai_core::app::ALLOW_NON_DARWIN_ENV, "1");
    // the model's folder is a search path (read-only scan), so no file.read approval is needed
    let settings = load_settings_with_env(
        None,
        json!({"base_dir": tmp.join("b").display().to_string(),
               "logging": {"stderr": false, "file": false},
               "models": {"search_paths": [model_path().parent().unwrap().display().to_string()]}}),
        &BTreeMap::new(),
    )
    .unwrap();
    let app = Arc::new(CoreApplication::new(settings, None, None).unwrap());
    app.start().await.unwrap();
    app
}

async fn connect(app: &CoreApplication) -> IpcClient {
    let token = read_token_file(&app.settings.token_path()).unwrap();
    let options = ConnectOptions {
        client_name: "chat".into(),
        ..ConnectOptions::default()
    };
    IpcClient::connect(&app.settings.socket_path(), &token, options)
        .await
        .unwrap()
}

async fn rpc(client: &IpcClient, message_type: &str, payload: Value) -> Value {
    let message: ClientMessage =
        serde_json::from_value(json!({"type": message_type, "payload": payload})).unwrap();
    let request = IpcClient::build(message, Some(300_000));
    let expected = lai_contracts::ipc::response_type_for_request(message_type).unwrap();
    let reply = expect(
        client.request(&request, None, None).await.unwrap(),
        expected,
    )
    .unwrap_or_else(|e| panic!("{message_type}: {e}"));
    serde_json::to_value(&reply).unwrap()["payload"].clone()
}

async fn model_id(client: &IpcClient) -> Value {
    let listing = rpc(client, "model.list", json!({})).await;
    let path = model_path().display().to_string();
    listing["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["path"] == path.as_str())
        .expect("the model is listed")["id"]
        .clone()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a real model"]
async fn long_term_recall_agent_and_restart_with_qwen() {
    if std::env::var("LAI_REAL_MODEL").as_deref() != Ok("1") || !model_path().is_file() {
        eprintln!("set LAI_REAL_MODEL=1 (and have the Qwen3.5-9B Q5_K_M GGUF) to run");
        return;
    }
    let tmp = tempfile::Builder::new()
        .prefix("lai-")
        .tempdir_in("/tmp")
        .unwrap();
    let app = start(tmp.path()).await;
    let client = connect(&app).await;
    let id = model_id(&client).await;
    let t0 = Instant::now();
    rpc(
        &client,
        "model.load",
        json!({"model_id": id, "params": params()}),
    )
    .await;
    log(format_args!(
        "loaded in {:.1} s",
        t0.elapsed().as_secs_f64()
    ));
    // small budget so a few turns cross the thresholds (the setting's minimum is 4K)
    rpc(
        &client,
        "settings.update",
        json!({"values": {"memory.context_token_budget": 4000}}),
    )
    .await;

    let first = rpc(
        &client,
        "chat.send",
        json!({"text": "제 고양이 이름은 나비예요. 그리고 저는 매일 아침 아메리카노를 마셔요."}),
    )
    .await;
    let session_a = first["session_id"].clone();
    log(format_args!("A1: {}", first["text"]));
    for i in 0..3 {
        let reply = rpc(
            &client,
            "chat.send",
            json!({"text": format!("{}번째 메모: {} 한 줄로 요약해 줘.", i + 1, LONG.repeat(8))}),
        )
        .await;
        log(format_args!(
            "A{}: {} | prompt {}",
            i + 2,
            reply["text"],
            reply["prompt_tokens"]
        ));
    }
    let status =
        rpc(&client, "context.status", json!({"session_id": session_a})).await["status"].clone();
    log(format_args!("status: {status}"));
    assert_eq!(status["limit_tokens"], 4000);

    let t0 = Instant::now();
    let result = rpc(
        &client,
        "context.consolidate",
        json!({"session_id": session_a}),
    )
    .await;
    let report = &result["report"];
    log(format_args!(
        "consolidation: {report} in {:.1} s",
        t0.elapsed().as_secs_f64()
    ));
    if !report.is_null() {
        assert!(
            report["tokens_after"].as_i64().unwrap() < report["tokens_before"].as_i64().unwrap()
        );
        assert_eq!(result["status"]["generation"], report["generation_opened"]);
    }

    let hits = rpc(
        &client,
        "memory.search",
        json!({"query": {"text": "고양이 나비"}}),
    )
    .await["hits"]
        .clone();
    log(format_args!("memories: {hits}"));
    let nabi = hits
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["memory"]["content"].as_str().unwrap().contains("나비"))
        .expect("the cat's name was remembered")["memory"]
        .clone();
    assert_eq!(nabi["verification"], "user_stated"); // grounded in the user's own words
    let detail = rpc(&client, "memory.get", json!({"uid": nabi["uid"]})).await;
    assert!(detail["detail"]["memory"]["sources"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["trust"] == "user" && s["excerpt"].as_str().unwrap().contains("나비")));

    // agent: tools chosen by the real model, arguments validated by the core
    let t0 = Instant::now();
    let started = rpc(
        &client,
        "agent.run",
        json!({"goal": "123 곱하기 456을 계산기로 계산해서 결과만 알려줘.",
               "allowed_tools": ["calculator", "current_time"], "max_steps": 6}),
    )
    .await;
    let task_id = started["task"]["id"].clone();
    let task = loop {
        let message = tokio::time::timeout(Duration::from_secs(600), client.next_unsolicited())
            .await
            .expect("agent events")
            .expect("connection open");
        let message = serde_json::to_value(&message).unwrap();
        let task = &message["payload"]["task"];
        if message["type"] == "agent.task"
            && task["id"] == task_id
            && matches!(
                task["status"].as_str(),
                Some("succeeded" | "failed" | "cancelled")
            )
        {
            break task.clone();
        }
    };
    log(format_args!(
        "agent: {} {} tool calls {} in {:.1} s",
        task["status"],
        task["answer"],
        task["tool_calls"],
        t0.elapsed().as_secs_f64()
    ));
    assert_eq!(task["status"], "succeeded");
    assert!(task["tool_calls"].as_i64().unwrap() >= 1);
    assert!(task["answer"]
        .as_str()
        .unwrap_or("")
        .replace(',', "")
        .contains("56088"));
    client.close().await;
    app.stop().await.unwrap();

    // restart: a new core on the same database, a new conversation
    let app = start(tmp.path()).await;
    let client = connect(&app).await;
    let id = model_id(&client).await;
    rpc(
        &client,
        "model.load",
        json!({"model_id": id, "params": params()}),
    )
    .await;
    let new = rpc(&client, "chat.new_session", json!({})).await;
    let answer = rpc(
        &client,
        "chat.send",
        json!({"text": "제 고양이 이름이 뭐였죠?", "session_id": new["session"]["id"]}),
    )
    .await;
    log(format_args!("B1: {}", answer["text"]));
    assert_ne!(answer["session_id"], session_a);
    assert!(answer["text"].as_str().unwrap().contains("나비"));
    client.close().await;
    app.stop().await.unwrap();
}

/// Files under `<base>/prompt-states`, in whatever directory is in use.
fn state_files(base: &Path) -> Vec<PathBuf> {
    let list = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|found| found.flatten().map(|e| e.path()).collect())
            .unwrap_or_default()
    };
    list(&base.join("prompt-states"))
        .iter()
        .flat_map(|dir| list(dir))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a real model"]
async fn a_chat_is_not_read_again_and_deleting_it_deletes_what_was_read() {
    if std::env::var("LAI_REAL_MODEL").as_deref() != Ok("1") || !model_path().is_file() {
        return;
    }
    let tmp = tempfile::Builder::new()
        .prefix("lai")
        .tempdir_in("/tmp")
        .unwrap();
    let base = tmp.path().join("b");
    let app = start(tmp.path()).await;
    let client = connect(&app).await;
    let id = model_id(&client).await;
    let load = json!({"model_id": id, "params": params()});
    rpc(
        &client,
        "settings.update",
        json!({"values": {"chat.tools_enabled": false}}),
    )
    .await;
    let session = rpc(&client, "chat.new_session", json!({})).await["session"]["id"].clone();
    let texts = [
        format!(
            "{}이 계획에서 예산에 대한 내용만 한 문장으로 말해 줘.",
            LONG.repeat(25)
        ),
        "검토 회의는 언제 열어?".to_string(),
        "단계 순서를 다시 알려 줘.".to_string(),
    ];
    let mut waits = Vec::new();
    for text in &texts {
        rpc(&client, "model.load", load.clone()).await;
        let started = Instant::now();
        let reply = rpc(
            &client,
            "chat.send",
            json!({"session_id": session, "text": text, "overrides": {"max_tokens": 1}}),
        )
        .await;
        waits.push(started.elapsed());
        log(format_args!(
            "{:?} prompt={} files={} reply={}",
            started.elapsed(),
            reply["prompt_tokens"],
            state_files(&base).len(),
            reply["text"]
        ));
        rpc(&client, "model.unload", json!({})).await;
        assert_eq!(state_files(&base).len(), 1);
    }
    assert!(
        waits[1] * 2 < waits[0] && waits[2] * 2 < waits[0],
        "{waits:?}"
    );

    rpc(
        &client,
        "memory.delete",
        json!({"target": "session", "target_id": session}),
    )
    .await;
    assert!(state_files(&base).is_empty());
    client.close().await;
    app.stop().await.unwrap();
}
