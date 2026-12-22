//! End-to-end smoke test of the built binary: `serve` in the background, `ping` / `health` /
//! `backup` against it through the CLI client, then SIGTERM and a clean exit.

use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_lai-core");

/// A command for the binary without any inherited `LAI_*` configuration.
fn lai_core(args: &[&str]) -> Command {
    let mut cmd = Command::new(BIN);
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().to_uppercase().starts_with("LAI_") {
            cmd.env_remove(key);
        }
    }
    cmd.args(args);
    cmd
}

fn run(args: &[&str]) -> Output {
    lai_core(args).output().expect("run lai-core")
}

fn reply(args: &[&str]) -> Value {
    let out = run(args);
    assert!(
        out.status.success(),
        "{args:?} failed: {}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("JSON reply")
}

fn wait_exit(child: &mut Child, limit: Duration) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            return Some(status);
        }
        if Instant::now() > deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for(path: &Path, child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !path.exists() {
        if let Some(status) = child.try_wait().expect("try_wait") {
            panic!("serve exited early: {status}");
        }
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn serve_ping_health_and_sigterm() {
    // Short path: Darwin limits socket paths to 104 bytes.
    let tmp = tempfile::Builder::new()
        .prefix("lai-")
        .tempdir_in("/tmp")
        .unwrap();
    let base = tmp.path().join("b");
    let base_arg = base.to_str().unwrap();
    let mut server = lai_core(&["serve", "--base-dir", base_arg])
        .env("LAI_ALLOW_NON_DARWIN", "1")
        .env("LAI_LOGGING__STDERR", "false")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn serve");
    let socket = base.join("run/core.sock");
    let token = base.join("run/core.token");
    wait_for(&socket, &mut server);
    wait_for(&token, &mut server);

    let pong = reply(&["ping", "--base-dir", base_arg]);
    assert_eq!(pong["type"], "system.pong");
    assert_eq!(pong["payload"]["nonce"], "cli");

    let health = reply(&["health", "--base-dir", base_arg]);
    assert_eq!(health["type"], "system.health_report");
    assert_eq!(health["payload"]["status"], "ok");
    let names: Vec<&str> = health["payload"]["components"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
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
            "ipc_server"
        ]
    );

    let backup = reply(&["backup", "--base-dir", base_arg]);
    assert_eq!(backup["type"], "storage.backup_result");
    assert!(Path::new(backup["payload"]["backup_file"].as_str().unwrap()).is_file());

    // A second core on the same base dir refuses to start (instance lock).
    let second = lai_core(&["serve", "--base-dir", base_arg])
        .env("LAI_ALLOW_NON_DARWIN", "1")
        .env("LAI_LOGGING__STDERR", "false")
        .output()
        .unwrap();
    assert_eq!(second.status.code(), Some(3), "{second:?}");

    let killed = Command::new("kill")
        .args(["-TERM", &server.id().to_string()])
        .status()
        .expect("kill");
    assert!(killed.success());
    let status = wait_exit(&mut server, Duration::from_secs(30)).unwrap_or_else(|| {
        let _ = server.kill();
        panic!("serve did not stop after SIGTERM");
    });
    assert_eq!(status.code(), Some(0), "{status}");
    assert!(!socket.exists(), "socket left behind");
    assert!(!token.exists(), "token left behind");

    let log = std::fs::read_to_string(base.join("logs/core.log")).unwrap();
    assert!(log.contains("\"core.signal\""), "{log}");
    assert!(log.contains("\"core.stopped\""), "{log}");

    // With the core gone the client fails cleanly.
    let out = run(&["ping", "--base-dir", base_arg]);
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn check_config_and_schemas() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("b");
    let config = reply(&["check-config", "--base-dir", base.to_str().unwrap()]);
    assert_eq!(config["base_dir"], base.to_str().unwrap());

    let out = run(&["export-schemas", "--check"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out_dir = tmp.path().join("schemas");
    let out = run(&["export-schemas", "--out", out_dir.to_str().unwrap()]);
    assert!(out.status.success());
    let out = run(&[
        "export-schemas",
        "--check",
        "--out",
        out_dir.to_str().unwrap(),
    ]);
    assert!(out.status.success());

    let bad = run(&["serve", "--nope"]);
    assert_eq!(bad.status.code(), Some(2));
}

#[cfg(not(target_os = "macos"))]
#[test]
fn serve_requires_macos_unless_allowed() {
    let tmp = tempfile::tempdir().unwrap();
    let out = run(&[
        "serve",
        "--base-dir",
        tmp.path().join("b").to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(1));
    let err: Value = serde_json::from_slice(&out.stderr).unwrap();
    assert_eq!(err["error"], "CONFIG_INVALID");
}
