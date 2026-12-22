//! Shared helpers of the end-to-end tests: the real core (`CoreApplication`) over its real Unix
//! socket, the real IPC client, and the real engine worker process running the scripted fake
//! engine (`LAI_ENGINES_FAKE=1`, see `core/engines/src/lai_engines/fake.py`).
//!
//! Models are the tiny but structurally real GGUF / MLX files of `lai-infra-models`' test
//! fixtures, so discovery, estimates and the memory governor see real files; what the "model"
//! answers comes from a JSON spec next to it (`<file>.fake.json`, or `fake.json` in an MLX
//! directory).

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use uuid::Uuid;

use lai_contracts::ipc::{ClientEnvelope, ClientMessage, ServerEnvelope};
use lai_core::app::CoreApplication;
use lai_infra_ipc::client::{expect, EventHandler};
use lai_infra_ipc::{read_token_file, ClientError, ConnectOptions, IpcClient, RemoteError};
use lai_infrastructure::{load_settings_with_env, AppSettings};
use lai_platform::DarwinPeerVerifier;

#[path = "../../../lai-infra-models/tests/common/mod.rs"]
pub mod tiny;

pub const GB: i64 = 1_000_000_000;

/// Python `SMALL_PARAMS`.
pub fn small_params() -> Value {
    json!({"temperature": 0.0, "top_p": 1.0, "top_k": 0, "context_length": 2048, "max_tokens": 64})
}

/// `small_params()` with some keys replaced.
pub fn params_with(extra: Value) -> Value {
    let mut params = small_params();
    for (k, v) in extra.as_object().unwrap() {
        params[k] = v.clone();
    }
    params
}

/// The engine worker of every core started by these tests runs the fake engine.
pub fn fake_engine_env() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../engines/src");
        std::env::set_var("PYTHONPATH", src.canonicalize().unwrap());
        std::env::set_var("LAI_ENGINES_FAKE", "1");
        #[cfg(not(target_os = "macos"))]
        std::env::set_var(lai_core::app::ALLOW_NON_DARWIN_ENV, "1");
        if let Some(python) = std::env::var_os("LAI_TEST_PYTHON") {
            std::env::set_var("LAI_ENGINE_PYTHON", python);
        }
    });
}

/// A short directory under /tmp (Darwin limits socket paths to 104 bytes).
pub fn short_tmp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("lai-")
        .tempdir_in("/tmp")
        .unwrap()
}

/// Python `make_settings(short_tmp, **overrides)`: base dir `<tmp>/b`, no log output.
pub fn make_settings(tmp: &Path, overrides: Value) -> AppSettings {
    try_settings(tmp, overrides).unwrap()
}

pub fn try_settings(tmp: &Path, overrides: Value) -> lai_contracts::errors::LaiResult<AppSettings> {
    let mut merged = json!({
        "base_dir": tmp.join("b").display().to_string(),
        "logging": {"stderr": false, "file": false},
        // No pressure sampling (and so no extra helper process) unless a test asks for it: the
        // Resource Governor has its own tests (e2e_governor.rs).
        "governor": {"source": "none"},
    });
    for (k, v) in overrides.as_object().unwrap() {
        merged[k] = v.clone();
    }
    load_settings_with_env(None, merged, &BTreeMap::new())
}

pub async fn start(settings: AppSettings) -> Arc<CoreApplication> {
    let app = start_with_tools(settings).await;
    // Tools in chat ask the model first whether a message needs tools, which would take one of
    // the scripted replies; only the tests of that feature (e2e_chat_tools.rs) turn it on.
    let mut off = serde_json::Map::new();
    off.insert("chat.tools_enabled".into(), json!(false));
    app.settings_service.update(off, "test").await.unwrap();
    app
}

/// A started core with the user settings as they are (tools in chat on by default).
pub async fn start_with_tools(settings: AppSettings) -> Arc<CoreApplication> {
    fake_engine_env();
    let app = Arc::new(CoreApplication::new(settings, None, None).unwrap());
    app.start().await.unwrap();
    app
}

/// Python `factory`: settings with `models.auto_restart_on_crash` on, the tiny MLX and GGUF
/// models in the models folder (each answering `spec`), then a started core.
pub async fn factory(tmp: &Path, overrides: Value) -> Arc<CoreApplication> {
    let mut overrides = overrides;
    let mut models = json!({"auto_restart_on_crash": true});
    if let Some(extra) = overrides.get("models").and_then(Value::as_object) {
        for (k, v) in extra {
            models[k] = v.clone();
        }
    }
    overrides["models"] = models;
    let settings = make_settings(tmp, overrides);
    let dir = settings.models_dir();
    std::fs::create_dir_all(&dir).unwrap();
    if !dir.join("tiny-mlx").exists() {
        mlx_model(&dir.join("tiny-mlx"), json!({"reply": "hello from mlx"}));
        gguf_model(&dir.join("tiny.gguf"), json!({"reply": "hello from gguf"}));
    }
    start(settings).await
}

// --------------------------------------------------------------------------- models

/// Write the fake engine's spec for a model file or MLX directory.
pub fn write_spec(model: &Path, spec: Value) {
    let target = if model.is_dir() {
        model.join("fake.json")
    } else {
        PathBuf::from(format!("{}.fake.json", model.display()))
    };
    std::fs::write(target, serde_json::to_vec(&spec).unwrap()).unwrap();
}

pub fn gguf_model(path: &Path, spec: Value) -> PathBuf {
    tiny::build_gguf_llama(path);
    write_spec(path, spec);
    path.to_path_buf()
}

pub fn mlx_model(path: &Path, spec: Value) -> PathBuf {
    tiny::build_mlx_llama(path, tiny::TinyDims::default());
    write_spec(path, spec);
    path.to_path_buf()
}

/// A GGUF whose size on disk (what the estimator counts as weights) is `size`, sparse.
pub fn sparse_gguf(path: &Path, size: u64, spec: Value) {
    gguf_model(path, spec);
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(size)
        .unwrap();
}

/// A reply that streams until cancelled (Python `never_stop=True` models).
pub fn endless() -> Value {
    json!({"reply": "na ", "never_stop": true, "token_delay": 0.005})
}

// --------------------------------------------------------------------------- client

pub async fn connect(app: &CoreApplication, name: &str) -> IpcClient {
    let token = read_token_file(&app.settings.token_path()).unwrap();
    let options = ConnectOptions {
        client_name: name.into(),
        server_verifier: Some(Arc::new(DarwinPeerVerifier::default())),
        ..ConnectOptions::default()
    };
    IpcClient::connect(&app.settings.socket_path(), &token, options)
        .await
        .unwrap()
}

/// A request envelope validated exactly as the server validates what the Swift app sends.
pub fn envelope(message_type: &str, payload: Value, timeout_ms: Option<i64>) -> ClientEnvelope {
    let message: ClientMessage =
        serde_json::from_value(json!({"type": message_type, "payload": payload})).unwrap();
    IpcClient::build(message, timeout_ms)
}

pub type Events = Arc<Mutex<Vec<Value>>>;

/// A handler that records every event as JSON.
pub fn recorder() -> (Events, EventHandler) {
    let events: Events = Arc::default();
    let sink = events.clone();
    let handler: EventHandler =
        Arc::new(move |m: ServerEnvelope| sink.lock().unwrap().push(as_json(&m)));
    (events, handler)
}

pub fn as_json(message: &ServerEnvelope) -> Value {
    serde_json::to_value(message).unwrap()
}

/// Send `type` with `payload`; the response payload, or the error.
pub async fn rpc(
    client: &IpcClient,
    message_type: &str,
    payload: Value,
) -> Result<Value, ClientError> {
    rpc_with(client, message_type, payload, Some(120_000), None).await
}

pub async fn rpc_with(
    client: &IpcClient,
    message_type: &str,
    payload: Value,
    timeout_ms: Option<i64>,
    on_event: Option<EventHandler>,
) -> Result<Value, ClientError> {
    let request = envelope(message_type, payload, timeout_ms);
    let expected =
        lai_contracts::ipc::response_type_for_request(message_type).expect("a request type");
    let reply = expect(client.request(&request, None, on_event).await?, expected)?;
    Ok(as_json(&reply)["payload"].clone())
}

/// `rpc` that must succeed.
pub async fn ok(client: &IpcClient, message_type: &str, payload: Value) -> Value {
    match rpc(client, message_type, payload).await {
        Ok(v) => v,
        Err(e) => panic!("{message_type} failed: {e}"),
    }
}

/// The remote error of a call that must fail.
pub fn remote(result: Result<Value, ClientError>) -> RemoteError {
    match result {
        Err(ClientError::Remote(e)) => e,
        Err(other) => panic!("not a remote error: {other}"),
        Ok(v) => panic!("expected an error, got {v}"),
    }
}

pub fn code(err: &RemoteError) -> String {
    err.code().as_str().to_string()
}

pub fn model_by_name(listing: &Value, suffix: &str) -> Value {
    let matches: Vec<&Value> = listing["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["path"].as_str().is_some_and(|p| p.ends_with(suffix)))
        .collect();
    assert_eq!(matches.len(), 1, "{suffix}: {listing}");
    matches[0].clone()
}

/// Python `load`: the listed model whose path ends with `suffix`, loaded with `params`.
pub async fn load(client: &IpcClient, suffix: &str, params: Option<Value>) -> (Value, Value) {
    let listing = ok(client, "model.list", json!({})).await;
    let model = model_by_name(&listing, suffix);
    let status = rpc_with(
        client,
        "model.load",
        json!({"model_id": model["id"], "params": params.unwrap_or_else(small_params)}),
        Some(300_000),
        None,
    )
    .await
    .unwrap_or_else(|e| panic!("load {suffix}: {e}"));
    (model, status["status"].clone())
}

pub async fn status(client: &IpcClient) -> Value {
    ok(client, "model.get_status", json!({})).await["status"].clone()
}

pub async fn state_is(client: &IpcClient, state: &str) -> bool {
    status(client).await["state"] == state
}

/// Poll `predicate` every 100 ms until it holds (30 s limit).
pub async fn wait_for<F, Fut>(mut predicate: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = Instant::now() + Duration::from_secs(30);
    while !predicate().await {
        assert!(Instant::now() < deadline, "condition not reached in time");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub fn pid_alive(pid: i64) -> bool {
    if cfg!(target_os = "linux") {
        // A zombie is gone for our purposes (its parent reaps it soon).
        return std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            !stat
                .rsplit_once(')')
                .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
        });
    }
    signal(pid, "-0")
}

fn signal(pid: i64, flag: &str) -> bool {
    std::process::Command::new("kill")
        .args([flag, &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// SIGKILL `pid` (a crashed engine).
pub fn kill9(pid: i64) {
    assert!(signal(pid, "-KILL"), "kill {pid}");
}

pub async fn audit_types(app: &CoreApplication) -> Vec<String> {
    app.database
        .run_raw(|conn| {
            let mut stmt = conn.prepare("SELECT event_type FROM audit_log ORDER BY id")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect()
        })
        .await
        .unwrap()
        .unwrap()
}

pub async fn count_rows(app: &CoreApplication, table: &'static str) -> i64 {
    app.database
        .run_raw(move |conn| {
            conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
        })
        .await
        .unwrap()
        .unwrap()
}

/// Every generation's prompt, as the fake engine logged it (`prompt_log`).
pub fn prompts(log: &Path) -> Vec<Vec<String>> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|line| {
            let entry: Value = serde_json::from_str(line).unwrap();
            entry["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["content"].as_str().unwrap().to_string())
                .collect()
        })
        .collect()
}

// --------------------------------------------------------------------------- agent

/// A scripted agent decision calling `tool`.
pub fn call(tool: &str, arguments: Value) -> String {
    json!({"thought": "도구를 사용한다", "action": "call_tool", "tool": tool,
           "arguments": arguments, "answer": ""})
    .to_string()
}

/// A scripted final answer.
pub fn final_answer(answer: &str) -> String {
    json!({"thought": "끝", "action": "final_answer", "tool": "", "arguments": {}, "answer": answer})
        .to_string()
}

fn terminal_task_event(message: &Value, task_id: &str) -> bool {
    message["type"] == "agent.task"
        && message["payload"]["task"]["id"] == task_id
        && matches!(
            message["payload"]["task"]["status"].as_str(),
            Some("succeeded" | "failed" | "cancelled")
        )
}

/// Python `finish`: collect the broadcast agent events until the task's terminal `agent.task`.
pub async fn finish(client: &IpcClient, task_id: &str, events: &Events) -> Value {
    if let Some(done) = events
        .lock()
        .unwrap()
        .iter()
        .find(|m| terminal_task_event(m, task_id))
    {
        return done["payload"]["task"].clone();
    }
    loop {
        let message = tokio::time::timeout(Duration::from_secs(30), client.next_unsolicited())
            .await
            .expect("agent events in time")
            .expect("connection open");
        let message = as_json(&message);
        events.lock().unwrap().push(message.clone());
        if terminal_task_event(&message, task_id) {
            return message["payload"]["task"].clone();
        }
    }
}

pub fn uuid_str(value: &Value) -> String {
    Uuid::parse_str(value.as_str().unwrap())
        .unwrap()
        .to_string()
}

// --------------------------------------------------------------------------- leak audits (Phase 9)

/// What this process has open: one entry per file descriptor, the path or kind it points at
/// (`socket:[..]`, `pipe:[..]`, a file path). Linux reads `/proc/self/fd`, macOS `lsof`.
pub fn open_fds() -> Vec<String> {
    if cfg!(target_os = "linux") {
        let Ok(dir) = std::fs::read_dir("/proc/self/fd") else {
            return Vec::new();
        };
        let mut out: Vec<String> = dir
            .filter_map(|e| e.ok())
            .filter_map(|e| std::fs::read_link(e.path()).ok())
            .map(|p| p.display().to_string())
            .collect();
        out.sort();
        return out;
    }
    let output = std::process::Command::new("lsof")
        .args(["-n", "-P", "-F", "n", "-p", &std::process::id().to_string()])
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    let mut out: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|l| l.strip_prefix('n').map(str::to_string))
        .collect();
    out.sort();
    out
}

/// Open descriptors on SQLite files (`.sqlite3`, `-wal`, `-shm`): one connection holds a few.
pub fn sqlite_fds() -> usize {
    open_fds()
        .iter()
        .filter(|p| p.contains(".sqlite3"))
        .count()
}

/// Every live (non-zombie) descendant of `root`, with its command line.
pub fn descendants(root: u32) -> Vec<(i64, String)> {
    let output = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,stat=,command="])
        .output()
        .expect("ps");
    let rows: Vec<(i64, i64, String, String)> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let pid = parts.next()?.parse().ok()?;
            let ppid = parts.next()?.parse().ok()?;
            let stat = parts.next()?.to_string();
            let command = parts.collect::<Vec<_>>().join(" ");
            Some((pid, ppid, stat, command))
        })
        .collect();
    let mut found = Vec::new();
    let mut frontier = vec![root as i64];
    while let Some(parent) = frontier.pop() {
        for (pid, ppid, stat, command) in &rows {
            if *ppid == parent {
                frontier.push(*pid);
                if !stat.starts_with('Z') && !command.starts_with("ps ") {
                    found.push((*pid, command.clone()));
                }
            }
        }
    }
    found
}

/// Wait until this process has no live descendants (subprocesses are stopped asynchronously).
pub async fn wait_no_descendants() {
    let me = std::process::id();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let left = descendants(me);
        if left.is_empty() {
            return;
        }
        assert!(Instant::now() < deadline, "leaked subprocesses: {left:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
