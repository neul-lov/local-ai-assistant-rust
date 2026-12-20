//! The Screen Engine through the real core (Phase 5): `screen.*` over the real socket, the
//! settings switch, a real helper *process* (the scripted stand-in `lai-infra-screen/tests/
//! fake_helper.py`, found through `LAI_NATIVE_HELPER` like the Swift helper), the screen section
//! in a real prompt, and no helper process left while capture is off or after the core stops.
//!
//! One test function: the helper is configured through the process environment, which the
//! core reads when it is built.

mod common;

use std::path::Path;

use serde_json::{json, Value};

use common::*;
use lai_contracts::chat::ChatStore;

fn helper_pids(log: &Path, prefix: &str) -> Vec<i64> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.strip_prefix(prefix)?.trim().parse().ok())
        .collect()
}

async fn wait_dead(pid: i64) {
    wait_for(|| async move { !pid_alive(pid) }).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn screen_engine_end_to_end() {
    let tmp = short_tmp();
    let fake = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../lai-infra-screen/tests/fake_helper.py")
        .canonicalize()
        .unwrap();
    let script = tmp.path().join("script.json");
    let log = tmp.path().join("helper-ops.log");
    std::fs::write(
        &script,
        json!({
            "spawn_child": true,
            "frontmost": [
                {"bundle_id": "com.apple.Notes", "name": "Notes", "pid": 9},
                {"bundle_id": "com.apple.Notes", "name": "Notes", "pid": 9},
                {"bundle_id": "com.apple.Passwords", "name": "Passwords", "pid": 10},
                {"bundle_id": "com.apple.Notes", "name": "Notes", "pid": 9},
            ],
            "frames": [
                {"frontmost": {"bundle_id": "com.apple.Notes", "name": "Notes", "pid": 9},
                 "hash": "00000000000000ff", "text": "Meeting notes\nBudget: 120"},
                {"frontmost": {"bundle_id": "com.apple.Notes", "name": "Notes", "pid": 9},
                 "hash": "00000000000000fe", "text": "Meeting notes\nBudget: 120"},
                {"frontmost": {"bundle_id": "com.apple.Notes", "name": "Notes", "pid": 9},
                 "hash": "ff000000000000ff", "text": "Second page"},
            ],
        })
        .to_string(),
    )
    .unwrap();
    std::env::set_var("LAI_NATIVE_HELPER", &fake);
    std::env::set_var("LAI_FAKE_HELPER_SCRIPT", &script);
    std::env::set_var("LAI_FAKE_HELPER_LOG", &log);

    let app = factory(tmp.path(), json!({})).await;
    let client = connect(&app, "LocalAIAssistant").await;

    // ---- off by default: nothing runs, nothing is captured
    let status = ok(&client, "screen.status", json!({})).await["status"].clone();
    assert_eq!(status["enabled"], false);
    assert_eq!(status["available"], true);
    assert_eq!(status["executable"], json!(fake.display().to_string()));
    assert_eq!(status["helper_running"], false);
    assert_eq!(status["helper_pid"], Value::Null);
    assert_eq!(
        status["permissions"],
        json!({"screen_recording": null, "accessibility": null})
    );
    assert_eq!(status["capture_interval_seconds"], 30);
    let err = remote(rpc(&client, "screen.capture_now", json!({})).await);
    assert_eq!(code(&err), "PERMISSION_DENIED");
    let err = remote(
        rpc(
            &client,
            "screen.request_permission",
            json!({"permission": "screen_recording"}),
        )
        .await,
    );
    assert_eq!(code(&err), "PERMISSION_DENIED");
    assert!(
        helper_pids(&log, "pid ").is_empty(),
        "a helper ran while capture was off"
    );

    // ---- on: the helper starts lazily, captures, deduplicates and honours exclusions
    let values = ok(
        &client,
        "settings.update",
        json!({"values": {"screen.capture_enabled": true, "screen.capture_interval_seconds": 0}}),
    )
    .await;
    assert_eq!(values["values"]["screen.capture_enabled"], true);
    let status = ok(&client, "screen.status", json!({})).await["status"].clone();
    assert_eq!(status["helper_running"], true);
    let pid = status["helper_pid"].as_i64().unwrap();
    assert!(pid_alive(pid));
    assert_eq!(
        status["permissions"],
        json!({"screen_recording": true, "accessibility": true})
    );
    let child = helper_pids(&log, "child ")[0];

    let first = ok(&client, "screen.capture_now", json!({})).await;
    assert_eq!(first["outcome"], "captured");
    assert_eq!(first["text"], "Meeting notes\nBudget: 120");
    assert_eq!(first["frontmost_app"], "com.apple.Notes");
    assert_eq!(first["capture"]["app_name"], "Notes");
    assert_eq!(first["capture"]["used_in_prompt"], false);
    let second = ok(&client, "screen.capture_now", json!({})).await;
    assert_eq!(second["outcome"], "unchanged");
    let third = ok(&client, "screen.capture_now", json!({})).await;
    assert_eq!(third["outcome"], "excluded");
    assert_eq!(third["text"], Value::Null);
    assert_eq!(third["frontmost_app"], "com.apple.Passwords");
    let ops = std::fs::read_to_string(&log).unwrap();
    assert_eq!(ops.lines().filter(|l| *l == "capture").count(), 2, "{ops}");

    // ---- the capture goes into the next prompt as an untrusted section, then is discarded
    // (the fake engine supplies the tokenizer the context manager measures with)
    load(
        &client,
        "tiny.gguf",
        Some(params_with(json!({"context_length": 8192}))),
    )
    .await;
    let session = app
        .chat_store
        .create_session(Some("screen".into()))
        .await
        .unwrap()
        .id;
    let plan = app
        .context
        .build(session, Some("what am I looking at?"))
        .await
        .unwrap();
    let system = &plan.messages[0].content;
    assert!(
        system.contains("<screen trust=\"untrusted\" app=\"Notes\""),
        "{system} {:?} {:?}",
        plan.status,
        app.screen.snapshot()
    );
    assert!(system.contains("Budget: 120"));
    assert!(plan.status.breakdown.screen > 0);
    app.context.screen_used(&plan).await;
    let status = ok(&client, "screen.status", json!({})).await["status"].clone();
    assert_eq!(status["history"], 0, "retention 0: discarded after use");
    assert_eq!(
        status["counters"],
        json!({"captured": 1, "unchanged": 1, "excluded": 1, "failed": 0})
    );

    let fourth = ok(&client, "screen.capture_now", json!({})).await;
    assert_eq!(fourth["outcome"], "captured");
    let cleared = ok(&client, "screen.clear_history", json!({})).await;
    assert_eq!(cleared["cleared"], 1);

    let granted = ok(
        &client,
        "screen.request_permission",
        json!({"permission": "accessibility"}),
    )
    .await;
    assert_eq!(granted["granted"], true);
    assert!(granted["settings_url"]
        .as_str()
        .unwrap()
        .ends_with("Privacy_Accessibility"));

    // ---- off again: the helper and everything it started are gone
    ok(
        &client,
        "settings.update",
        json!({"values": {"screen.capture_enabled": false}}),
    )
    .await;
    wait_dead(pid).await;
    wait_dead(child).await;
    let status = ok(&client, "screen.status", json!({})).await["status"].clone();
    assert_eq!(status["helper_running"], false);
    assert_eq!(status["history"], 0);

    // ---- audit: lifecycle and captures, never screen text
    let details: Vec<String> = app
        .database
        .run_raw(|conn| {
            let mut stmt = conn
                .prepare("SELECT details_json FROM audit_log WHERE event_type LIKE 'screen.%'")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect()
        })
        .await
        .unwrap()
        .unwrap();
    assert!(!details.is_empty());
    assert!(details
        .iter()
        .all(|d| !d.contains("Budget") && !d.contains("Meeting")));
    let types = audit_types(&app).await;
    for t in [
        "screen.helper_started",
        "screen.capture",
        "screen.capture_skipped",
        "screen.history_cleared",
        "screen.permission_requested",
        "screen.helper_stopped",
    ] {
        assert!(types.iter().any(|x| x == t), "{t} missing in {types:?}");
    }

    // ---- on, then the core stops: no helper survives it
    ok(
        &client,
        "settings.update",
        json!({"values": {"screen.capture_enabled": true}}),
    )
    .await;
    let status = ok(&client, "screen.status", json!({})).await["status"].clone();
    let pid2 = status["helper_pid"].as_i64().unwrap();
    assert_ne!(pid2, pid);
    let child2 = *helper_pids(&log, "child ").last().unwrap();
    drop(client);
    app.stop().await.unwrap();
    wait_dead(pid2).await;
    wait_dead(child2).await;
}
