//! Hybrid model routing end to end: the real core over real IPC, the engine worker running the
//! scripted fake engine, a helper process standing in for the screen and the Keychain, and a cloud
//! provider on 127.0.0.1. No test reaches a real provider or needs a key.
//!
//! Checked: public work goes to the cloud and loads nothing here; a cloud that is offline or over
//! its limit hands over without losing the conversation or running a tool twice; private work never
//! leaves; large models load on demand and leave at once; the key is nowhere but in the Keychain.

mod common;
#[path = "../../lai-infra-cloud/tests/fake_cloud/mod.rs"]
mod fake_cloud;

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};

use common::*;
use fake_cloud::{Answer, FakeCloud};
use lai_core::app::CoreApplication;
use lai_infra_ipc::IpcClient;

const SCREEN_TEXT: &str = "Invoice 4471 is due Friday";

/// Files of the stand-in helper. The variables belong to the whole process, so every test here
/// shares them.
fn helper() -> &'static Path {
    static DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = short_tmp();
        let fake = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../lai-infra-screen/tests/fake_helper.py")
            .canonicalize()
            .unwrap();
        let notes = json!({"bundle_id": "com.apple.Notes", "name": "Notes", "pid": 9});
        let script = json!({
            "frontmost": [notes],
            "frames": [{"frontmost": notes, "hash": "00000000000000ff", "text": SCREEN_TEXT}],
        });
        std::fs::write(dir.path().join("script.json"), script.to_string()).unwrap();
        std::env::set_var("LAI_NATIVE_HELPER", &fake);
        std::env::set_var("LAI_FAKE_HELPER_SCRIPT", dir.path().join("script.json"));
        std::env::set_var("LAI_FAKE_HELPER_KEYCHAIN", dir.path().join("keychain.json"));
        dir
    })
    .path()
}

struct World {
    tmp: tempfile::TempDir,
    app: Arc<CoreApplication>,
    client: IpcClient,
    cloud: FakeCloud,
}

/// A core whose cloud provider is `cloud` and whose large local model is `tiny.gguf`.
async fn world(settings: Value) -> World {
    helper();
    let tmp = short_tmp();
    let app = factory(tmp.path(), settings).await;
    let client = connect(&app, "LocalAIAssistant").await;
    let cloud = FakeCloud::start().await;
    let models = ok(&client, "model.list", json!({})).await;
    let world = World {
        tmp,
        app,
        client,
        cloud,
    };
    world
        .set(json!({
            "routing.cloud_provider": "custom",
            "routing.cloud_base_url": world.cloud.base_url,
            "routing.cloud_model": "test-model",
            "routing.worker_model_id": model_by_name(&models, "tiny.gguf")["id"],
            "inference.context_length": 8192,
            "inference.max_response_length": 256,
        }))
        .await;
    world
}

impl World {
    async fn set(&self, values: Value) {
        ok(&self.client, "settings.update", json!({"values": values})).await;
    }

    fn log(&self) -> PathBuf {
        self.tmp.path().join("prompts.jsonl")
    }

    /// What the large local model answers, in order.
    fn local(&self, replies: &[&str]) {
        write_spec(
            &self.app.settings.models_dir().join("tiny.gguf"),
            json!({"replies": replies, "prompt_log": self.log().display().to_string()}),
        );
    }

    async fn say(&self, session: Option<&Value>, text: &str) -> Value {
        let mut payload = json!({"text": text});
        if let Some(session) = session {
            payload["session_id"] = session.clone();
        }
        rpc_with(&self.client, "chat.send", payload, Some(60_000), None)
            .await
            .unwrap()
    }

    async fn new_chat(&self) -> Value {
        ok(
            &self.client,
            "chat.new_session",
            json!({"title": "새 대화"}),
        )
        .await["session"]["id"]
            .clone()
    }

    async fn routing(&self) -> Value {
        ok(&self.client, "routing.status", json!({})).await["status"].clone()
    }

    async fn worker_gone(&self) {
        wait_for(|| async { self.routing().await["worker"]["state"] == "unloaded" }).await;
        assert!(self.routing().await["worker"]["worker_pid"].is_null());
    }

    async fn session(&self, id: &Value) -> Value {
        let payload = json!({"session_id": id, "limit": 10});
        ok(&self.client, "chat.history", payload).await["session"].clone()
    }

    async fn stop(self) {
        self.client.close().await;
        self.app.stop().await.unwrap();
    }
}

fn tier(reply: &Value) -> &str {
    reply["route"]["tier"].as_str().unwrap_or("none")
}

#[tokio::test(flavor = "multi_thread")]
async fn public_chat_uses_the_cloud_and_loads_nothing_here() {
    let w = world(json!({})).await;
    w.cloud.push(Answer::text("Rust는 메모리 안전한 언어예요."));
    w.cloud.push(Answer::text("소유권이 핵심이에요."));
    let first = w.say(None, "Rust가 뭐야?").await;
    assert_eq!(first["text"], "Rust는 메모리 안전한 언어예요.");
    assert_eq!(tier(&first), "cloud_free");
    assert_eq!(first["route"]["model_id"], "test-model");
    let second = w.say(Some(&first["session_id"]), "더 알려줘").await;
    assert_eq!(second["text"], "소유권이 핵심이에요.");
    // The cloud got the conversation, and no key was needed or sent.
    let seen = w.cloud.seen();
    assert_eq!(seen.len(), 2);
    assert!(
        seen[1].text().contains("메모리 안전한"),
        "{}",
        seen[1].text()
    );
    assert!(seen[0].authorization.is_none());
    let status = w.routing().await;
    assert_eq!(status["route"]["tier"], "cloud_free", "{status}");
    assert_eq!(status["cloud"]["state"], "ready");
    assert_eq!(status["worker"]["state"], "unloaded");
    assert_eq!(status["router"]["state"], "unloaded");
    let dashboard = ok(&w.client, "dashboard.snapshot", json!({})).await;
    assert_eq!(dashboard["routing"]["route"]["tier"], "cloud_free");
    assert!(prompts(&w.log()).is_empty());
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_used_up_free_limit_hands_over_to_the_local_model_which_leaves_right_after() {
    let w = world(json!({})).await;
    w.local(&["로컬 답변이에요."]);
    w.cloud.push(Answer::text("안녕하세요!"));
    w.cloud
        .push(Answer::Status(429, Some(120), "{\"error\":{}}".into()));
    let first = w.say(None, "Rust가 뭐야?").await;
    let session = &first["session_id"];
    let second = w.say(Some(session), "더 알려줘").await;
    assert_eq!(second["text"], "로컬 답변이에요.");
    assert_eq!(tier(&second), "heavy_local");
    assert_eq!(second["route"]["fell_back"], true);
    assert_eq!(second["route"]["reason"], "rate_limited");
    // It had the whole conversation.
    let prompt = prompts(&w.log())[0].join("\n");
    assert!(
        prompt.contains("Rust가 뭐야?") && prompt.contains("안녕하세요!"),
        "{prompt}"
    );
    w.worker_gone().await;
    let status = w.routing().await;
    assert_eq!(status["cloud"]["state"], "cooling_down", "{status}");
    assert_eq!(status["cloud"]["last_failure"], "rate_limited");
    assert!(status["cloud"]["retry_at"].is_string());
    // While the provider asked to wait it is not asked again.
    w.local(&["또 로컬이에요."]);
    let third = w.say(Some(session), "하나 더").await;
    assert_eq!(third["text"], "또 로컬이에요.");
    assert_eq!(w.cloud.count(), 2);
    w.worker_gone().await;
    // A cloud failure is no reason to keep the conversation local for good.
    assert_eq!(w.session(session).await["local_only"], false);
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn offline_answers_come_from_this_mac() {
    let w = world(json!({})).await;
    w.local(&["오프라인 답변."]);
    // A port nobody listens on.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    w.set(json!({"routing.cloud_base_url": format!("http://127.0.0.1:{port}/v1")}))
        .await;
    let reply = w.say(None, "하늘은 왜 파래?").await;
    assert_eq!(reply["text"], "오프라인 답변.");
    assert_eq!(reply["route"]["reason"], "offline");
    assert_eq!(reply["route"]["fell_back"], true);
    w.worker_gone().await;
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn private_messages_stay_and_so_does_everything_after_them() {
    let w = world(json!({})).await;
    w.cloud.otherwise(Answer::text("구름"));
    w.local(&["비밀은 여기 있어요."]);
    let first = w.say(None, "하늘은 왜 파래?").await;
    assert_eq!(tier(&first), "cloud_free");
    let session = &first["session_id"];
    let private = w
        .say(Some(session), "내 비밀번호는 orange-42야, 기억해")
        .await;
    assert_eq!(private["text"], "비밀은 여기 있어요.");
    assert_eq!(tier(&private), "heavy_local");
    assert_eq!(private["route"]["fell_back"], false);
    w.local(&["네."]);
    let after = w.say(Some(session), "고마워").await;
    assert_eq!(tier(&after), "heavy_local", "the turn before was private");
    assert_eq!(w.session(session).await["local_only"], true);
    // Another conversation may use the cloud, and hears nothing of it.
    let other = w.new_chat().await;
    assert_eq!(
        tier(&w.say(Some(&other), "바다는 왜 파래?").await),
        "cloud_free"
    );
    // Marked by the user: for one message, or from the app's menu.
    w.local(&["로컬."]);
    let payload = json!({"text": "산은 왜 높아?", "session_id": other, "local_only": true});
    let marked = rpc_with(&w.client, "chat.send", payload, Some(60_000), None)
        .await
        .unwrap();
    assert_eq!(tier(&marked), "heavy_local");
    let third = w.new_chat().await;
    let marked = ok(
        &w.client,
        "chat.set_local_only",
        json!({"session_id": third}),
    )
    .await;
    assert_eq!(marked["session"]["local_only"], true);
    w.local(&["로컬."]);
    assert_eq!(
        tier(&w.say(Some(&third), "강은 왜 길어?").await),
        "heavy_local"
    );
    let sent = w.cloud.all_text();
    for word in ["orange-42", "비밀번호", "비밀은", "고마워", "산은", "강은"] {
        assert!(!sent.contains(word), "{word} went to the cloud");
    }
    assert_eq!(w.cloud.count(), 2);
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_private_message_without_a_local_model_fails_and_is_never_sent() {
    let w = world(json!({})).await;
    w.cloud.otherwise(Answer::text("구름"));
    w.set(json!({"routing.worker_model_id": ""})).await;
    let session = w.new_chat().await;
    for text in ["지금 화면 요약해줘", "하늘은 왜 파래?"] {
        let payload = json!({"text": text, "session_id": session});
        let err = remote(rpc(&w.client, "chat.send", payload).await);
        assert_eq!(code(&err), "MODEL_NOT_LOADED", "{err:?}");
        assert_eq!(err.payload.details["reason"], "private_needs_local_model");
    }
    w.set(json!({"routing.mode": "local_only"})).await;
    let other = w.new_chat().await;
    let payload = json!({"text": "하늘은 왜 파래?", "session_id": other});
    let err = remote(rpc(&w.client, "chat.send", payload).await);
    assert_eq!(code(&err), "MODEL_NOT_LOADED", "{err:?}");
    assert_eq!(w.cloud.count(), 0);
    w.stop().await;
}

async fn run_agent(w: &World, goal: &str, tools: Value) -> (String, Events) {
    let (events, handler) = recorder();
    let started = rpc_with(
        &w.client,
        "agent.run",
        json!({"goal": goal, "allowed_tools": tools}),
        Some(120_000),
        Some(handler),
    )
    .await
    .unwrap();
    (started["task"]["id"].as_str().unwrap().to_string(), events)
}

/// How often each tool ran.
async fn tool_runs(w: &World, task_id: &str) -> Vec<String> {
    let detail = ok(&w.client, "agent.get", json!({"task_id": task_id})).await;
    detail["detail"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["phase"] == "execute")
        .map(|s| s["tool"].as_str().unwrap_or_default().to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_task_goes_on_locally_when_the_cloud_stops_and_repeats_no_tool() {
    let w = world(json!({})).await;
    w.cloud.push(Answer::text(&call(
        "calculator",
        json!({"expression": "6*7"}),
    )));
    // Half a plan, then the connection is gone.
    let second = call("calculator", json!({"expression": "1+1"}));
    w.cloud
        .push(Answer::Broken(vec![second.chars().take(30).collect()]));
    w.local(&[&final_answer("답은 42")]);
    let (task_id, events) = run_agent(&w, "6 곱하기 7 계산해줘", json!(["calculator"])).await;
    let task = finish(&w.client, &task_id, &events).await;
    assert_eq!(task["status"], "succeeded", "{task}");
    assert_eq!(task["answer"], "답은 42");
    assert_eq!(tool_runs(&w, &task_id).await, ["calculator"]);
    // The local model saw the result the cloud's step had produced.
    assert!(prompts(&w.log())[0].join("\n").contains("42"));
    assert_eq!(w.cloud.count(), 2);
    w.worker_gone().await;
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_task_that_reads_the_screen_never_goes_back_to_the_cloud() {
    let w = world(json!({})).await;
    w.set(json!({"screen.capture_enabled": true, "screen.capture_interval_seconds": 0}))
        .await;
    w.cloud.push(Answer::text(&call(
        "calculator",
        json!({"expression": "6*7"}),
    )));
    w.cloud.push(Answer::text(&call("screen_read", json!({}))));
    w.cloud
        .otherwise(Answer::text(&final_answer("구름이 답했다")));
    w.local(&[
        &call("calculator", json!({"expression": "2*3"})),
        &final_answer("요약했어요"),
    ]);
    // The goal says nothing private: the task turns private when it picks the tool.
    let tools = json!(["calculator", "screen_read"]);
    let (task_id, events) = run_agent(&w, "필요한 것을 계산해서 정리해줘", tools).await;
    let c = &w.client;
    wait_for(|| async move {
        let pending = ok(c, "approvals.list", json!({})).await;
        !pending["approvals"].as_array().unwrap().is_empty()
    })
    .await;
    // Nothing large sits in memory while the user decides.
    assert_eq!(w.routing().await["worker"]["state"], "unloaded");
    let approval = ok(c, "approvals.list", json!({})).await["approvals"][0].clone();
    let yes = json!({"approval_id": approval["id"], "allow": true, "scope": "once"});
    ok(c, "approvals.decide", yes).await;
    let task = finish(c, &task_id, &events).await;
    assert_eq!(task["status"], "succeeded", "{task}");
    assert_eq!(task["answer"], "요약했어요");
    assert_eq!(
        tool_runs(&w, &task_id).await,
        ["calculator", "screen_read", "calculator"]
    );
    assert_eq!(w.cloud.count(), 2, "asked again after the screen was read");
    assert!(!w.cloud.all_text().contains(SCREEN_TEXT));
    let local = std::fs::read_to_string(w.log()).unwrap();
    assert!(local.contains(SCREEN_TEXT), "the local model got the text");
    w.worker_gone().await;
    w.stop().await;
}

/// Every file below `dir`.
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(t) if t.is_dir() => out.extend(files(&path)),
            Ok(t) if t.is_file() => out.push(path),
            _ => {}
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn the_key_is_only_in_the_keychain_and_goes_only_to_its_provider() {
    const KEY: &str = "test-cloud-key-93kd02";
    let w = world(json!({"logging": {"stderr": false, "file": true, "level": "DEBUG"}})).await;
    let saved = ok(
        &w.client,
        "routing.set_key",
        json!({"provider": "custom", "key": KEY}),
    )
    .await;
    assert_eq!(saved["status"]["cloud"]["key_saved"], true, "{saved}");
    w.cloud.push(Answer::text("네"));
    w.cloud
        .push(Answer::Status(401, None, json!({"error": KEY}).to_string()));
    w.local(&["로컬"]);
    let first = w.say(None, "하늘은 왜 파래?").await;
    assert_eq!(
        w.cloud.seen()[0].authorization.as_deref(),
        Some(format!("Bearer {KEY}").as_str())
    );
    // A refused key: the answer comes from here, the reason is told, the key is not.
    let second = w.say(Some(&first["session_id"]), "바다는?").await;
    assert_eq!(second["route"]["reason"], "auth", "{second}");
    w.worker_gone().await;
    w.set(json!({"routing.worker_model_id": ""})).await;
    w.cloud
        .push(Answer::Status(401, None, json!({"error": KEY}).to_string()));
    let payload = json!({"text": "산은?", "session_id": first["session_id"]});
    let err = remote(rpc(&w.client, "chat.send", payload).await);
    assert_eq!(err.payload.details["cloud_failure"], "auth", "{err:?}");
    let settings = ok(&w.client, "settings.get", json!({})).await;
    let audit: String = audit_types(&w.app).await.join(" ");
    assert!(audit.contains("routing.set_key"));
    for text in [
        first.to_string(),
        second.to_string(),
        format!("{err:?}"),
        settings.to_string(),
        saved.to_string(),
    ] {
        assert!(!text.contains(KEY), "{text}");
    }
    let keychain = std::fs::read_to_string(helper().join("keychain.json")).unwrap();
    assert!(keychain.contains(KEY));
    // Another address does not get it.
    let elsewhere = FakeCloud::start().await;
    elsewhere.otherwise(Answer::text("네"));
    w.set(json!({"routing.cloud_base_url": elsewhere.base_url}))
        .await;
    let other = w.new_chat().await;
    w.say(Some(&other), "강은?").await;
    assert!(elsewhere.seen()[0].authorization.is_none());
    w.set(json!({"routing.cloud_base_url": w.cloud.base_url}))
        .await;
    // Removed from the Keychain too.
    let removed = ok(&w.client, "routing.set_key", json!({"provider": "custom"})).await;
    assert_eq!(removed["status"]["cloud"]["key_saved"], false);
    let keychain = std::fs::read_to_string(helper().join("keychain.json")).unwrap();
    assert!(!keychain.contains(KEY));
    let bad = json!({"provider": "nobody", "key": KEY});
    let err = remote(rpc(&w.client, "routing.set_key", bad).await);
    assert!(!format!("{err:?}").contains(KEY), "{err:?}");
    // On disk: the database (with its write-ahead log), logs, backups.
    let base = w.tmp.path().to_path_buf();
    let on_disk = files(&base);
    assert!(on_disk
        .iter()
        .any(|p| p.extension().is_some_and(|e| e == "log")));
    for path in &on_disk {
        let bytes = std::fs::read(path).unwrap_or_default();
        let found = bytes.windows(KEY.len()).any(|w| w == KEY.as_bytes());
        assert!(!found, "the key is in {}", path.display());
    }
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_tiny_model_names_chats_and_leaves_when_the_chat_closes() {
    let w = world(json!({})).await;
    let tiny = gguf_model(
        &w.app.settings.models_dir().join("router.gguf"),
        json!({"replies": [
            r#"{"complexity":"agent_tool","sensitivity":"public","target":"cloud_free"}"#,
            "하늘이 파란 이유",
            r#"{"complexity":"simple","sensitivity":"public","target":"tiny_local"}"#,
            "천만에요!",
            r#"{"complexity":"agent_tool","sensitivity":"private","target":"heavy_local"}"#,
        ]}),
    );
    assert!(tiny.exists());
    let models = ok(&w.client, "model.list", json!({"refresh": true})).await;
    let id = model_by_name(&models, "router.gguf")["id"].clone();
    w.set(json!({"routing.router_model_id": id})).await;
    ok(&w.client, "chat.presence", json!({"open": true})).await;
    wait_for(|| async { w.routing().await["router"]["state"] == "ready" }).await;
    let pid = w.routing().await["router"]["worker_pid"].as_i64().unwrap();

    w.cloud.push(Answer::text("산란 때문이에요."));
    let first = w.say(None, "하늘은 왜 파래?").await;
    assert_eq!(tier(&first), "cloud_free");
    let session = &first["session_id"];
    wait_for(|| async { w.session(session).await["title"] == "하늘이 파란 이유" }).await;
    let thanks = w.say(Some(session), "고마워").await;
    assert_eq!(thanks["text"], "천만에요!");
    assert_eq!(tier(&thanks), "tiny_local");
    // It may add privacy where the fixed rules see none.
    w.local(&["로컬"]);
    let health = w
        .say(Some(session), "요즘 머리가 자주 아픈데 왜 그럴까?")
        .await;
    assert_eq!(tier(&health), "heavy_local");
    assert_eq!(w.session(session).await["local_only"], true);
    assert_eq!(w.cloud.count(), 1);
    // Both models never needed the cloud's key, and the tiny one stays only as long as the chat.
    assert_eq!(w.routing().await["router"]["state"], "ready");
    ok(&w.client, "chat.presence", json!({"open": false})).await;
    wait_for(|| async { w.routing().await["router"]["state"] == "unloaded" }).await;
    wait_for(|| async { !pid_alive(pid) }).await;
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_tools_run_with_the_cloud_and_the_reply_keeps_their_results() {
    let w = world(json!({})).await;
    w.set(json!({"chat.tools_enabled": true})).await;
    w.cloud.push(Answer::text(r#"{"use_tools": true}"#));
    w.cloud.push(Answer::text(&call(
        "calculator",
        json!({"expression": "12*(3+4)"}),
    )));
    w.cloud.push(Answer::text(&final_answer("84")));
    // The reply itself hits the limit: the local model writes it from the same results.
    w.cloud.push(Answer::status(429));
    w.local(&["84입니다."]);
    let reply = w.say(None, "12 곱하기 (3 더하기 4)는?").await;
    assert_eq!(reply["text"], "84입니다.", "{reply}");
    assert!(reply["tool_task_id"].is_string());
    assert_eq!(reply["route"]["fell_back"], true);
    assert_eq!(w.cloud.count(), 4);
    let prompt = prompts(&w.log())[0].join("\n");
    assert!(
        prompt.contains("<tool_results") && prompt.contains("84"),
        "{prompt}"
    );
    w.worker_gone().await;
    w.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_engine_switch_stops_cloud_answers_too() {
    let w = world(json!({})).await;
    w.cloud.otherwise(Answer::Silent);
    let (_, handler) = recorder();
    let sending = rpc_with(
        &w.client,
        "chat.send",
        json!({"text": "하늘은 왜 파래?"}),
        Some(60_000),
        Some(handler),
    );
    let switching = async {
        wait_for(|| async { w.cloud.count() == 1 }).await;
        w.set(json!({"engine.enabled": false})).await;
    };
    let (sent, ()) = tokio::join!(
        async { tokio::time::timeout(Duration::from_secs(20), sending).await },
        switching
    );
    let sent = sent.expect("the answer in progress was stopped");
    if let Ok(reply) = sent {
        assert_eq!(reply["finish_reason"], "cancelled", "{reply}");
    }
    let err = remote(rpc(&w.client, "chat.send", json!({"text": "바다는?"})).await);
    assert_eq!(code(&err), "SUSPENDED", "{err:?}");
    assert_eq!(w.cloud.count(), 1);
    w.stop().await;
}

/// A new tool has to be put on one side: does it show the screen or the user's accounts?
#[tokio::test(flavor = "multi_thread")]
async fn every_tool_is_known_to_be_private_or_public() {
    // The searches mark a task private themselves when they find something local-only.
    const PUBLIC: &[&str] = &[
        "browser_back",
        "browser_click",
        "browser_downloads",
        "browser_open",
        "browser_press",
        "browser_scroll",
        "browser_select",
        "browser_snapshot",
        "browser_type",
        "browser_upload",
        "calculator",
        "conversation_search",
        "create_note",
        "current_time",
        "list_apps",
        "list_shortcuts",
        "memory_remember",
        "memory_search",
        "open_app",
        "web_read",
        "web_search",
        "working_memory_get",
        "working_memory_set",
    ];
    let w = world(json!({})).await;
    let listing = ok(&w.client, "agent.list", json!({})).await;
    for tool in listing["tools"].as_array().unwrap() {
        let name = tool["name"].as_str().unwrap();
        let private = lai_application::privacy::PRIVATE_TOOLS.contains(&name);
        assert_eq!(w.app.tools.is_private(name), private, "{name}");
        assert!(
            private != PUBLIC.contains(&name),
            "{name}: private or public?"
        );
    }
    w.stop().await;
}
