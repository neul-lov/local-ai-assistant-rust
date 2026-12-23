//! The phase 2-4 handlers through the real, in-process core and its Unix socket (ports of the
//! model-free parts of Python `test_phase3_core.py`, `test_model_runtime.py` and
//! `test_phase4_notifications.py`).

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};

use lai_contracts::ipc::ClientMessage;
use lai_core::app::CoreApplication;
use lai_infra_ipc::{read_token_file, ClientError, ConnectOptions, IpcClient};
use lai_infrastructure::{load_settings_with_env, AppSettings};

fn settings(base: &Path) -> AppSettings {
    load_settings_with_env(
        None,
        json!({"base_dir": base.display().to_string(), "logging": {"stderr": false, "file": false}}),
        &BTreeMap::new(),
    )
    .unwrap()
}

async fn start(base: &Path) -> Arc<CoreApplication> {
    #[cfg(not(target_os = "macos"))]
    std::env::set_var(lai_core::app::ALLOW_NON_DARWIN_ENV, "1");
    let app = Arc::new(CoreApplication::new(settings(base), None, None).unwrap());
    app.start().await.unwrap();
    app
}

async fn connect(app: &CoreApplication, name: &str) -> IpcClient {
    let token = read_token_file(&app.settings.token_path()).unwrap();
    let options = ConnectOptions {
        client_name: name.into(),
        ..ConnectOptions::default()
    };
    IpcClient::connect(&app.settings.socket_path(), &token, options)
        .await
        .unwrap()
}

/// Send `type` with `payload`; the response payload, or the error.
async fn rpc(client: &IpcClient, message_type: &str, payload: Value) -> Result<Value, ClientError> {
    let message: ClientMessage =
        serde_json::from_value(json!({"type": message_type, "payload": payload})).unwrap();
    let reply = client.call(message, None, None).await?;
    Ok(serde_json::to_value(&reply).unwrap()["payload"].clone())
}

fn remote_code(err: ClientError) -> String {
    match err {
        ClientError::Remote(e) => e.code().as_str().to_string(),
        other => panic!("not a remote error: {other}"),
    }
}

fn proposal() -> Value {
    json!({"kind": "semantic", "subject": "user", "predicate": "favorite_coffee",
           "object": "플랫화이트", "content": "사용자는 플랫화이트를 좋아한다.",
           "importance": 0.6, "tags": ["coffee"]})
}

#[tokio::test(flavor = "multi_thread")]
async fn memory_api_over_ipc() {
    let tmp = tempfile::Builder::new()
        .prefix("lai-")
        .tempdir_in("/tmp")
        .unwrap();
    let app = start(&tmp.path().join("b")).await;
    let client = connect(&app, "settings").await;

    let made = rpc(&client, "chat.new_session", json!({"title": null}))
        .await
        .unwrap();
    let id = made["session"]["id"].as_str().unwrap().to_string();
    let renamed = rpc(
        &client,
        "chat.rename_session",
        json!({"session_id": id, "title": "  여행 계획 "}),
    )
    .await
    .unwrap();
    assert_eq!(renamed["session"]["title"], "여행 계획");
    let listed = rpc(&client, "chat.sessions", json!({"limit": 10}))
        .await
        .unwrap();
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["id"], id.as_str());
    let missing = rpc(
        &client,
        "chat.rename_session",
        json!({"session_id": "00000000-0000-4000-8000-000000000000", "title": "x"}),
    )
    .await
    .unwrap_err();
    assert_eq!(remote_code(missing), "NOT_FOUND");

    let written = rpc(&client, "memory.remember", json!({"proposal": proposal()}))
        .await
        .unwrap();
    assert_eq!(written["result"]["outcome"], "created");
    assert_eq!(written["result"]["memory"]["verification"], "user_stated");
    let uid = written["result"]["memory"]["uid"]
        .as_str()
        .unwrap()
        .to_string();
    let again = rpc(&client, "memory.remember", json!({"proposal": proposal()}))
        .await
        .unwrap();
    assert_eq!(again["result"]["outcome"], "merged");

    let hits = rpc(
        &client,
        "memory.search",
        json!({"query": {"text": "좋아하는 커피 플랫화이트"}}),
    )
    .await
    .unwrap();
    let hit_ids: Vec<&str> = hits["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["memory"]["uid"].as_str().unwrap())
        .collect();
    assert_eq!(hit_ids, [uid.as_str()]);
    let updated = rpc(
        &client,
        "memory.update",
        json!({"uid": uid, "object": "라떼", "content": "사용자는 라떼를 좋아한다."}),
    )
    .await
    .unwrap();
    assert_eq!(updated["result"]["memory"]["version"], 2);
    let detail = rpc(&client, "memory.get", json!({"uid": uid}))
        .await
        .unwrap();
    let versions = detail["detail"]["versions"].as_array().unwrap();
    assert_eq!(versions.len(), 2);
    assert_eq!(versions.last().unwrap()["object"], "라떼");
    let retracted = rpc(
        &client,
        "memory.retract",
        json!({"uid": uid, "reason": "더 이상 사실이 아님"}),
    )
    .await
    .unwrap();
    assert_eq!(retracted["result"]["memory"]["status"], "retracted");
    let none = rpc(&client, "memory.search", json!({"query": {"text": "라떼"}}))
        .await
        .unwrap();
    assert_eq!(none["hits"], json!([]));
    let unknown = rpc(
        &client,
        "memory.get",
        json!({"uid": "00000000-0000-4000-8000-000000000000"}),
    )
    .await
    .unwrap_err();
    assert_eq!(remote_code(unknown), "NOT_FOUND");

    let mut pet = proposal();
    pet["predicate"] = json!("pet");
    pet["object"] = json!("나비");
    pet["content"] = json!("사용자의 고양이는 나비다.");
    rpc(&client, "memory.remember", json!({"proposal": pet}))
        .await
        .unwrap();
    let exported = rpc(
        &client,
        "memory.export",
        json!({"include_archive": true, "include_sensitive": false}),
    )
    .await
    .unwrap();
    let directory = Path::new(exported["directory"].as_str().unwrap()).to_path_buf();
    assert_eq!(
        directory.parent().unwrap(),
        app.settings.data_dir().join("exports")
    );
    assert_eq!(
        std::fs::metadata(&directory).unwrap().permissions().mode() & 0o7777,
        0o700
    );
    let mut files: Vec<String> = exported["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            Path::new(f.as_str().unwrap())
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    files.sort();
    assert_eq!(files, ["archive.jsonl", "memories.jsonl", "memories.md"]);
    assert!(std::fs::read_to_string(directory.join("memories.md"))
        .unwrap()
        .contains("나비"));

    let erased = rpc(
        &client,
        "memory.delete",
        json!({"target": "memory", "target_id": uid.to_uppercase()}),
    )
    .await
    .unwrap();
    assert_eq!(erased["report"]["removed"]["memories"], 1);
    assert!(rpc(&client, "memory.get", json!({"uid": uid}))
        .await
        .is_err());

    // context, agent and browser endpoints answer without a model
    // (the context status is estimated while no local model is loaded: the cloud may answer)
    let status = rpc(&client, "context.status", json!({"session_id": id}))
        .await
        .unwrap();
    assert!(status["status"]["model_id"].is_null(), "{status}");
    assert!(status["status"]["prompt_tokens"].as_i64().unwrap() > 0);
    let agents = rpc(&client, "agent.list", json!({})).await.unwrap();
    assert_eq!(agents["tasks"], json!([]));
    let tools: Vec<&str> = agents["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(
        tools.contains(&"memory_search") && tools.contains(&"browser_open"),
        "{tools:?}"
    );
    let browser = rpc(&client, "browser.sessions", json!({})).await.unwrap();
    assert_eq!(browser["status"]["sessions"], json!([]));

    client.close().await;
    app.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_dashboard_notifications_and_clear() {
    let tmp = tempfile::Builder::new()
        .prefix("lai-")
        .tempdir_in("/tmp")
        .unwrap();
    let app = start(&tmp.path().join("b")).await;
    // every dispatchable request type has a handler
    let registered = app.router.registered_types();
    let wanted: std::collections::BTreeSet<&str> = ClientMessage::TYPES
        .iter()
        .copied()
        .filter(|t| !matches!(*t, "auth.hello" | "request.cancel"))
        .collect();
    assert_eq!(registered, wanted);
    let client = connect(&app, "LocalAIAssistant").await;

    let values = rpc(&client, "settings.get", json!({})).await.unwrap();
    let keys: Vec<&str> = values["definitions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["key"].as_str().unwrap())
        .collect();
    for key in [
        "inference.temperature",
        "permissions.approval_timeout_seconds",
        "memory.persist_chat",
        "ui.appearance",
        "resources.model_memory_budget_bytes",
    ] {
        assert!(keys.contains(&key), "{key}");
    }
    let updated = rpc(
        &client,
        "settings.update",
        json!({"values": {"inference.temperature": 0.2, "ui.appearance": "dark"}}),
    )
    .await
    .unwrap();
    assert_eq!(updated["values"]["inference.temperature"], 0.2);
    assert_eq!(updated["values"]["ui.appearance"], "dark");
    for bad in [
        json!({"inference.temperature": 9}),
        json!({"ui.appearance": "pink"}),
        json!({"inference.max_response_length": 9000, "inference.context_length": 4096}),
    ] {
        let err = rpc(&client, "settings.update", json!({"values": bad}))
            .await
            .unwrap_err();
        assert_eq!(remote_code(err), "VALIDATION_FAILED", "{bad}");
    }
    let err = rpc(
        &client,
        "settings.update",
        json!({"values": {"no.such.key": 1}}),
    )
    .await
    .unwrap_err();
    assert_eq!(remote_code(err), "NOT_FOUND");
    let one = rpc(&client, "settings.get", json!({"keys": ["ui.appearance"]}))
        .await
        .unwrap();
    assert_eq!(one["values"], json!({"ui.appearance": "dark"}));

    let models = rpc(&client, "model.list", json!({})).await.unwrap();
    assert_eq!(models["hard_cap_bytes"], 15_000_000_000_i64);
    assert_eq!(models["status"]["state"], "unloaded");
    let refused = rpc(&client, "chat.send", json!({"text": "hi"}))
        .await
        .unwrap_err();
    assert_eq!(remote_code(refused), "MODEL_NOT_LOADED");

    let dashboard = rpc(&client, "dashboard.snapshot", json!({})).await.unwrap();
    assert_eq!(dashboard["health"], "ok");
    assert_eq!(dashboard["suspended"], false);
    let power = rpc(&client, "system.power", json!({"event": "sleep"}))
        .await
        .unwrap();
    assert_eq!(power["suspended"], true);
    let power = rpc(&client, "system.power", json!({"event": "wake"}))
        .await
        .unwrap();
    assert_eq!(power["suspended"], false);
    assert_eq!(power["model_state"], "unloaded");
    assert_eq!(
        rpc(&client, "tasks.list", json!({})).await.unwrap()["tasks"],
        json!([])
    );
    assert_eq!(
        rpc(&client, "approvals.list", json!({})).await.unwrap()["approvals"],
        json!([])
    );
    assert_eq!(
        rpc(&client, "permissions.list", json!({})).await.unwrap()["grants"],
        json!([])
    );

    let sub = rpc(&client, "ui.subscribe", json!({"after_seq": 0}))
        .await
        .unwrap();
    assert_eq!(sub["notifications"], json!([]));
    assert_eq!(sub["disconnect_grace_seconds"], 15);
    assert_eq!(
        rpc(&client, "ui.ack", json!({"seqs": [1]})).await.unwrap()["acked"],
        0
    );

    let before = rpc(&client, "memory.stats", json!({})).await.unwrap()["stats"]["sessions"]
        .as_i64()
        .unwrap();
    rpc(&client, "chat.new_session", json!({"title": "t"}))
        .await
        .unwrap();
    let stats = rpc(&client, "memory.stats", json!({})).await.unwrap();
    assert_eq!(stats["stats"]["sessions"], before + 1);
    let cleared = rpc(&client, "memory.clear", json!({})).await.unwrap();
    assert_eq!(cleared["sessions_deleted"], before + 1);
    let stats = rpc(&client, "memory.stats", json!({})).await.unwrap();
    assert_eq!(stats["stats"]["sessions"], 0);

    client.close().await;
    app.stop().await.unwrap();
}
