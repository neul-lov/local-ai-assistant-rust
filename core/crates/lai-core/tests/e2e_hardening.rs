//! Phase 9 hardening through the real core: crash recovery of the `serve` process (SIGKILL in the
//! middle of an agent task), database corruption at the app level, the IPC trust boundary on the
//! real socket, and credential isolation (secrets never reach the database, the logs or the
//! audit trail).
//!
//! Prompt injection through the native helper has its own binary (`e2e_injection.rs`), since it
//! configures the helper through the process environment.

mod common;

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;

use common::*;
use lai_contracts::storage::RecoveryAction;
use lai_infra_ipc::{read_token_file, ConnectOptions, IpcClient, SecretToken};
use lai_platform::DarwinPeerVerifier;

const BIN: &str = env!("CARGO_BIN_EXE_lai-core");

// --------------------------------------------------------------------------- the serve process

fn serve(base: &Path) -> Child {
    let mut cmd = Command::new(BIN);
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().to_uppercase().starts_with("LAI_") {
            cmd.env_remove(key);
        }
    }
    let engines = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../engines/src")
        .canonicalize()
        .unwrap();
    cmd.args(["serve", "--base-dir", base.to_str().unwrap()])
        .env("LAI_ALLOW_NON_DARWIN", "1")
        .env("LAI_LOGGING__STDERR", "false")
        .env("LAI_ENGINES_FAKE", "1")
        .env("LAI_GOVERNOR__SOURCE", "none")
        .env("PYTHONPATH", engines)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(python) = std::env::var_os("LAI_TEST_PYTHON") {
        cmd.env("LAI_ENGINE_PYTHON", python);
    }
    cmd.spawn().expect("spawn serve")
}

async fn ready(base: &Path, child: &mut Child) -> IpcClient {
    let socket = base.join("run/core.sock");
    let token = base.join("run/core.token");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("serve exited early: {status}");
        }
        if socket.exists() && token.exists() {
            if let Ok(token) = read_token_file(&token) {
                let options = ConnectOptions {
                    client_name: "LocalAIAssistant".into(),
                    server_verifier: Some(Arc::new(DarwinPeerVerifier::default())),
                    ..ConnectOptions::default()
                };
                if let Ok(client) = IpcClient::connect(&socket, &token, options).await {
                    return client;
                }
            }
        }
        assert!(Instant::now() < deadline, "serve never became ready");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn wait_exit(child: &mut Child) -> std::process::ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "serve did not exit");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn models(base: &Path) -> PathBuf {
    let dir = base.join("models");
    std::fs::create_dir_all(&dir).unwrap();
    gguf_model(&dir.join("tiny.gguf"), json!({"reply": "hi"}));
    dir.join("tiny.gguf")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_killed_core_leaves_no_orphans_and_recovers_on_restart() {
    let tmp = short_tmp();
    let base = tmp.path().join("b");
    let gguf = models(&base);
    // The model streams until stopped, so the agent task is mid-generation when the core dies.
    write_spec(&gguf, endless());
    let mut child = serve(&base);
    let client = ready(&base, &mut child).await;
    load(&client, "tiny.gguf", Some(small_params())).await;
    let worker = status(&client).await["worker_pid"]
        .as_i64()
        .expect("worker pid");
    let started = ok(
        &client,
        "agent.run",
        json!({"goal": "끝나지 않는 일", "allowed_tools": ["current_time"]}),
    )
    .await;
    let task_id = started["task"]["id"].as_str().unwrap().to_string();
    tokio::time::sleep(Duration::from_millis(500)).await;

    // ---- crash: SIGKILL, no shutdown code runs
    kill9(child.id() as i64);
    wait_exit(&mut child);
    drop(client);
    // The engine worker notices its parent is gone (its stdin closes) and exits: no orphan.
    let deadline = Instant::now() + Duration::from_secs(20);
    while pid_alive(worker) {
        assert!(Instant::now() < deadline, "engine worker {worker} orphaned");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // The socket and token of the dead core are still on disk (nobody removed them)...
    assert!(base.join("run/core.sock").exists());

    // ---- restart: the stale socket is replaced, the lock taken, the task marked interrupted
    write_spec(&gguf, json!({"reply": "hi"}));
    let mut child = serve(&base);
    let client = ready(&base, &mut child).await;
    let health = ok(&client, "system.health", json!({})).await;
    assert_eq!(health["status"], "ok", "{health}");
    let detail = ok(&client, "agent.get", json!({"task_id": task_id})).await;
    assert_eq!(
        detail["detail"]["task"]["status"], "interrupted",
        "{detail}"
    );
    // The database survived the crash intact.
    let db = base.join("data/lai.sqlite3");
    let db = if db.exists() { db } else { find_db(&base) };
    let integrity = Command::new("python3")
        .args([
            "-c",
            "import sqlite3,sys; print(sqlite3.connect(sys.argv[1]).execute('PRAGMA quick_check').fetchone()[0])",
            db.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&integrity.stdout).trim(), "ok");
    // The interrupted task can be resumed or left; a new one runs.
    load(&client, "tiny.gguf", Some(small_params())).await;
    let reply = ok(&client, "chat.send", json!({"text": "괜찮아?"})).await;
    assert_eq!(reply["text"], "hi");

    // ---- a clean stop after the recovery
    client.close().await;
    Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert_eq!(wait_exit(&mut child).code(), Some(0));
    assert!(!base.join("run/core.sock").exists());
    assert!(!base.join("run/core.token").exists());
}

fn find_db(base: &Path) -> PathBuf {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "sqlite3") {
                out.push(path);
            }
        }
    }
    let mut found = Vec::new();
    walk(base, &mut found);
    found
        .into_iter()
        .find(|p| !p.to_string_lossy().contains("backup"))
        .expect("database file")
}

// --------------------------------------------------------------------------- corruption

#[tokio::test(flavor = "multi_thread")]
async fn a_corrupted_database_comes_back_from_the_latest_backup() {
    let tmp = short_tmp();
    let app = factory(tmp.path(), json!({})).await;
    let client = connect(&app, "LocalAIAssistant").await;
    let remember = |content: &str| {
        json!({"proposal": {"kind": "semantic", "subject": "user", "content": content,
                            "importance": 0.5, "tags": []}})
    };
    let kept = ok(
        &client,
        "memory.remember",
        remember("사용자는 녹차를 좋아한다."),
    )
    .await;
    let kept = kept["result"]["memory"]["uid"].clone();
    ok(&client, "storage.backup", json!({})).await;
    let lost = ok(
        &client,
        "memory.remember",
        remember("사용자는 홍차도 마신다."),
    )
    .await;
    let lost = lost["result"]["memory"]["uid"].clone();
    let path = app.settings.database_path();
    client.close().await;
    app.stop().await.unwrap();
    drop(app);

    // Corrupt the header: the file is no longer a database.
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    let mut fh = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    fh.write_all(&b"\x00garbage-not-sqlite".repeat(8)).unwrap();
    drop(fh);

    let app = factory(tmp.path(), json!({})).await;
    let report = app.database.startup_report().unwrap();
    assert_eq!(
        report.recovery.action,
        RecoveryAction::RestoredFromBackup,
        "{report:?}"
    );
    assert!(!report.recovery.quarantined_files.is_empty());
    assert!(report.recovery.quarantined_files.iter().all(|f| f.exists()));
    assert_eq!(report.integrity, "ok");
    let client = connect(&app, "LocalAIAssistant").await;
    assert_eq!(
        ok(&client, "system.health", json!({})).await["status"],
        "ok"
    );
    // The core backs up on a clean stop, so the newest backup (the one restored) holds both.
    let restored = report
        .recovery
        .restored_from
        .clone()
        .expect("restored from a backup");
    let newest = std::fs::read_dir(restored.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "sqlite3"))
        .max()
        .unwrap();
    assert_eq!(restored, newest, "the latest backup is the one restored");
    for uid in [&kept, &lost] {
        let got = ok(&client, "memory.get", json!({"uid": uid})).await;
        assert!(got.to_string().contains("차"), "{got}");
    }
    // The audit log came back from the backup; the recovery itself is recorded on top of it.
    let audit = audit_types(&app).await;
    assert_eq!(
        audit
            .iter()
            .rev()
            .take(3)
            .filter(|t| *t == "storage.recovered")
            .count(),
        1,
        "{audit:?}"
    );
    client.close().await;
    app.stop().await.unwrap();
}

// --------------------------------------------------------------------------- IPC trust boundary

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_token_holder_gets_in() {
    let tmp = short_tmp();
    let app = start(make_settings(tmp.path(), json!({}))).await;
    let socket = app.settings.socket_path();
    let token_path = app.settings.token_path();
    assert_eq!(mode(&token_path), 0o600, "token file");
    assert_eq!(mode(socket.parent().unwrap()), 0o700, "run directory");
    assert_eq!(mode(&socket) & 0o077, 0, "socket is owner-only");

    let options = || ConnectOptions {
        client_name: "intruder".into(),
        server_verifier: Some(Arc::new(DarwinPeerVerifier::default())),
        ..ConnectOptions::default()
    };
    let token = read_token_file(&token_path).unwrap();
    // A wrong token of the right shape is refused, and the refusal is audited.
    let mut forged: Vec<char> = token.expose_secret().chars().collect();
    forged[0] = if forged[0] == 'a' { 'b' } else { 'a' };
    let forged = SecretToken::new(forged.into_iter().collect::<String>());
    assert!(IpcClient::connect(&socket, &forged, options())
        .await
        .is_err());
    // The right one works.
    let client = IpcClient::connect(&socket, &token, options())
        .await
        .unwrap();
    assert_eq!(
        ok(&client, "system.ping", json!({"nonce": "x"})).await["nonce"],
        "x"
    );
    assert_eq!(
        ok(&client, "system.health", json!({})).await["status"],
        "ok"
    );
    client.close().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let audit = audit_types(&app).await;
    assert!(audit.iter().any(|t| t.contains("auth")), "{audit:?}");
    // A new core start writes a new token: an old one never works again.
    app.stop().await.unwrap();
    drop(app);
    let app = start(make_settings(tmp.path(), json!({}))).await;
    assert!(IpcClient::connect(&socket, &token, options())
        .await
        .is_err());
    app.stop().await.unwrap();
}

// --------------------------------------------------------------------------- credential isolation

/// Everything the core wrote on disk under `base`, as bytes.
fn all_bytes(base: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if let Ok(bytes) = std::fs::read(&path) {
                out.push((path, bytes));
            }
        }
    }
    let mut out = Vec::new();
    walk(base, &mut out);
    out
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
}

#[tokio::test(flavor = "multi_thread")]
async fn secrets_never_reach_the_database_logs_or_audit() {
    let tmp = short_tmp();
    let app = factory(
        tmp.path(),
        json!({"logging": {"stderr": false, "file": true}}),
    )
    .await;
    let client = connect(&app, "LocalAIAssistant").await;
    let secrets = [
        "sk-live-9f8e7d6c5b4a39281706f5e4d3c2b1a0",
        "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdef0123",
    ];
    for secret in secrets {
        let proposal = json!({"proposal": {"kind": "semantic", "subject": "user",
            "content": format!("내 API 키는 {secret} 이다"), "importance": 0.5, "tags": []}});
        let result = rpc(&client, "memory.remember", proposal).await;
        let refused = match &result {
            Err(_) => true,
            Ok(v) => v["result"]["memory"].is_null(),
        };
        assert!(refused, "a secret was stored: {result:?}");
    }
    // A chat message carrying a secret is answered, but the secret is not kept in clear text
    // anywhere the core writes (transcript, archive, memory, audit, logs).
    let gguf = app.settings.models_dir().join("tiny.gguf");
    write_spec(&gguf, json!({"reply": "알겠어요."}));
    load(&client, "tiny.gguf", Some(small_params())).await;
    let _ = rpc(
        &client,
        "chat.send",
        json!({"text": format!("이 토큰 써줘 {}", secrets[1])}),
    )
    .await;
    // The user's own transcript keeps what they typed (owner-only files); long-term memory, the
    // audit trail and the logs never hold it.
    for (table, column) in [
        ("memories", "content"),
        ("memory_versions", "content"),
        ("audit_log", "details_json"),
    ] {
        for secret in secrets {
            let pattern = format!("%{secret}%");
            let n: i64 = app
                .database
                .run_raw(move |conn| {
                    conn.query_row(
                        &format!("SELECT count(*) FROM {table} WHERE {column} LIKE ?1"),
                        [pattern],
                        |r| r.get(0),
                    )
                })
                .await
                .unwrap()
                .unwrap();
            assert_eq!(n, 0, "{secret} in {table}.{column}");
        }
    }
    client.close().await;
    app.stop().await.unwrap();
    let base = app.settings.base_dir.clone();
    let db = app.settings.database_path();
    drop(app);
    assert_eq!(mode(&db), 0o600, "database file");
    assert_eq!(mode(db.parent().unwrap()) & 0o077, 0, "data directory");
    let logs: Vec<_> = all_bytes(&base.join("logs"));
    assert!(!logs.is_empty(), "the core wrote no log file");
    for (path, bytes) in logs {
        for secret in secrets {
            assert!(!contains(&bytes, secret), "{secret} in {}", path.display());
        }
    }
}
