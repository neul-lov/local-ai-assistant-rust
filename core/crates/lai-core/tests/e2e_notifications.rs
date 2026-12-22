//! The native UI push channel through the real core (port of Python
//! `tests/integration/test_phase4_notifications.py`): `ui.subscribe` / `ui.ack` over the real
//! socket, the SQLite outbox (replay after reconnect, TTL, immutable rows), live approval alerts,
//! task updates, the `ui.show_notifications` flag, and approvals denied when no UI is connected.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use uuid::Uuid;

use common::*;
use lai_application::notifications::NO_UI_REASON;
use lai_contracts::base::utc_now;
use lai_contracts::components::agent_core::{AgentTaskRecord, AgentTaskStatus};
use lai_contracts::components::native_ui::{NotificationOutbox, NOTIFICATION_TTL_SECONDS};
use lai_contracts::components::permissions::{
    Capability, GrantScope, PermissionDecision, PermissionRequest,
};
use lai_contracts::errors::LaiResult;
use lai_contracts::json_map;
use lai_core::app::CoreApplication;
use lai_infra_db::SqliteNotificationOutbox;
use lai_infra_ipc::IpcClient;

async fn next_notification(client: &IpcClient) -> Value {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), client.next_unsolicited())
            .await
            .expect("a notification in time")
            .expect("connection open");
        let message = as_json(&message);
        if message["type"] == "ui.notification" {
            return message["payload"]["notification"].clone();
        }
    }
}

fn request(confirm: bool) -> PermissionRequest {
    PermissionRequest {
        resource: Some("submit:https://example.com".into()),
        preview: Some("click 'Send'".into()),
        confirm,
        ..PermissionRequest::new(
            Capability::BrowserAutomation,
            "agent:pytest",
            "An agent task wants to submit a form in the browser.",
        )
    }
}

/// Start a request and wait until it is pending (or already decided).
async fn ask(
    app: &Arc<CoreApplication>,
    confirm: bool,
) -> tokio::task::JoinHandle<LaiResult<PermissionDecision>> {
    let permissions = app.permissions.clone();
    let task = tokio::spawn(async move { permissions.request(request(confirm)).await });
    for _ in 0..200 {
        if !app.permissions.pending().is_empty() || task.is_finished() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    task
}

fn task_record(status: AgentTaskStatus) -> AgentTaskRecord {
    let now = utc_now();
    AgentTaskRecord {
        id: Uuid::parse_str("66666666-7777-4888-8999-aaaaaaaaaaaa").unwrap(),
        session_id: None,
        goal: "요약해줘 \u{202e}exe.txt\u{07}".into(),
        status,
        allowed_tools: vec![],
        max_steps: 5,
        step_count: 1,
        tool_calls: 0,
        tainted: false,
        answer: None,
        error_code: None,
        error: None,
        requested_by: "pytest".into(),
        resume_count: 0,
        created_at: now,
        updated_at: now,
        finished_at: None,
        scheduler_run_id: None,
        local_only: false,
    }
}

fn seqs(notes: &Value) -> Vec<i64> {
    notes
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["seq"].as_i64().unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn subscribe_push_ack_and_replay() {
    let tmp = short_tmp();
    let app = start(make_settings(tmp.path(), json!({}))).await;
    let client = connect(&app, "LocalAIAssistant").await;
    let sub = ok(&client, "ui.subscribe", json!({"after_seq": 0})).await;
    assert_eq!(sub["notifications"], json!([]));
    assert_eq!(sub["disconnect_grace_seconds"], 15);
    let start_seq = sub["last_seq"].as_i64().unwrap();

    let asking = ask(&app, true).await;
    let alert = next_notification(&client).await;
    assert_eq!(alert["kind"], "approval_required");
    assert_eq!(alert["confirm"], true);
    assert_eq!(alert["show_system_notification"], true);
    assert_eq!(alert["title"], "Confirmation needed");
    assert!(alert["body"].as_str().unwrap().contains("click 'Send'"));
    let approval = app.permissions.pending()[0].clone();
    assert_eq!(alert["approval_id"], approval.id.to_string());
    assert!(alert["seq"].as_i64().unwrap() > start_seq);
    app.permissions
        .decide(approval.id, true, GrantScope::Once, true)
        .await
        .unwrap();
    assert!(asking.await.unwrap().unwrap().allowed);
    let resolved = next_notification(&client).await;
    assert_eq!(resolved["kind"], "approval_resolved");
    assert_eq!(resolved["title"], "Approved");

    // a task update; its goal is neutralized before it is shown
    let record = task_record(AgentTaskStatus::Succeeded);
    app.notifications.on_task(&record).await.unwrap();
    app.notifications.on_task(&record).await.unwrap(); // same state: once only
    let done = next_notification(&client).await;
    assert_eq!(done["kind"], "task_update");
    assert_eq!(done["title"], "Task finished");
    assert_eq!(done["body"], "요약해줘 exe.txt");
    assert!(
        tokio::time::timeout(Duration::from_millis(200), client.next_unsolicited())
            .await
            .is_err(),
        "nothing else was pushed"
    );

    // the approval alert was acknowledged when it was resolved; ack the other two
    let acked = ok(
        &client,
        "ui.ack",
        json!({"seqs": [resolved["seq"], done["seq"], done["seq"]]}),
    )
    .await;
    assert_eq!(acked["acked"], 2);
    let acked = ok(&client, "ui.ack", json!({"seqs": [resolved["seq"]]})).await;
    assert_eq!(acked["acked"], 0);
    client.close().await;

    // while no UI is connected, notifications wait in the outbox
    let n = app.notifications.clone();
    wait_for(|| {
        let n = n.clone();
        async move { n.subscriber_count() == 0 }
    })
    .await;
    let failed = task_record(AgentTaskStatus::Failed);
    app.notifications.on_task(&failed).await.unwrap();
    app.notifications
        .on_browser_closed(failed.id, "memory limit reached")
        .await
        .unwrap();
    app.notifications
        .on_browser_closed(failed.id, "agent task finished") // silent
        .await
        .unwrap();

    let client = connect(&app, "LocalAIAssistant").await;
    let sub = ok(&client, "ui.subscribe", json!({"after_seq": 0})).await;
    let kinds: Vec<(String, String)> = sub["notifications"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| {
            (
                n["kind"].as_str().unwrap().into(),
                n["title"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(
        kinds,
        [
            ("task_update".to_string(), "Task failed".to_string()),
            ("browser".to_string(), "Browser session closed".to_string())
        ]
    );
    let replayed = seqs(&sub["notifications"]);
    assert_eq!(sub["last_seq"], *replayed.last().unwrap());
    // not acked yet: another subscribe replays them again; after_seq skips older ones
    let again = ok(&client, "ui.subscribe", json!({"after_seq": replayed[0]})).await;
    let kinds: Vec<&str> = again["notifications"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["browser"]);
    let acked = ok(&client, "ui.ack", json!({"seqs": replayed})).await;
    assert_eq!(acked["acked"], 2);
    let empty = ok(&client, "ui.subscribe", json!({"after_seq": 0})).await;
    assert_eq!(empty["notifications"], json!([]));
    client.close().await;
    app.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn show_notifications_setting_and_ttl() {
    let tmp = short_tmp();
    let app = start(make_settings(tmp.path(), json!({}))).await;
    app.settings_service
        .update(json_map! {"ui.show_notifications" => false}, "pytest")
        .await
        .unwrap();
    app.notifications
        .on_task(&task_record(AgentTaskStatus::Interrupted))
        .await
        .unwrap();
    let client = connect(&app, "LocalAIAssistant").await;
    let sub = ok(&client, "ui.subscribe", json!({"after_seq": 0})).await;
    let notes = sub["notifications"].as_array().unwrap();
    assert_eq!(notes.len(), 1);
    let note = &notes[0];
    assert_eq!(note["show_system_notification"], false);
    assert_eq!(note["title"], "Task interrupted");
    let created: lai_contracts::base::Timestamp =
        serde_json::from_value(note["created_at"].clone()).unwrap();
    let expires: lai_contracts::base::Timestamp =
        serde_json::from_value(note["expires_at"].clone()).unwrap();
    assert_eq!(
        expires.seconds_since(&created),
        NOTIFICATION_TTL_SECONDS as f64
    );
    client.close().await;

    // past the 600 s reconnect window the notification is no longer replayed
    let outbox = SqliteNotificationOutbox::new(app.database.clone());
    let later = outbox
        .pending(0, expires.plus_seconds(1.0), 10)
        .await
        .unwrap();
    assert!(later.is_empty());

    // stored rows cannot be rewritten (only their acknowledgement)
    let seq = note["seq"].as_i64().unwrap();
    let forged = app
        .database
        .run_raw(move |conn| {
            conn.execute(
                "UPDATE ui_notifications SET title = 'forged' WHERE seq = ?1",
                [seq],
            )
        })
        .await
        .unwrap();
    assert!(forged.is_err(), "{forged:?}");
    let acked = app
        .database
        .run_raw(move |conn| {
            conn.execute(
                "UPDATE ui_notifications SET acked_at = '2026-12-18T00:00:00Z' WHERE seq = ?1",
                [seq],
            )
        })
        .await
        .unwrap();
    assert_eq!(acked.unwrap(), 1);
    app.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn approvals_are_denied_when_no_ui_is_connected() {
    let tmp = short_tmp();
    let app = start(make_settings(tmp.path(), json!({}))).await;
    app.settings_service
        .update(
            json_map! {"ui.approval_disconnect_grace_seconds" => 1},
            "pytest",
        )
        .await
        .unwrap();
    let client = connect(&app, "LocalAIAssistant").await;
    ok(&client, "ui.subscribe", json!({"after_seq": 0})).await;
    let asking = ask(&app, true).await;
    assert_eq!(
        next_notification(&client).await["kind"],
        "approval_required"
    );
    client.close().await; // the UI goes away with the approval still open

    // denied after the grace period, not the 120 s timeout
    let decision = tokio::time::timeout(Duration::from_secs(5), asking)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!decision.allowed);
    assert!(
        decision.reason.contains(NO_UI_REASON),
        "{}",
        decision.reason
    );
    // from now on, a new approval is denied at once
    let started = Instant::now();
    let decision = tokio::time::timeout(Duration::from_secs(2), ask(&app, false).await)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!decision.allowed);
    assert!(started.elapsed() < Duration::from_secs(1));

    // a UI that comes back gets its approvals again
    let client = connect(&app, "LocalAIAssistant").await;
    ok(&client, "ui.subscribe", json!({"after_seq": 0})).await;
    let asking = ask(&app, true).await;
    let alert = next_notification(&client).await;
    assert_eq!(alert["kind"], "approval_required");
    let id = Uuid::parse_str(alert["approval_id"].as_str().unwrap()).unwrap();
    app.permissions
        .decide(id, false, GrantScope::Once, false)
        .await
        .unwrap();
    assert!(!asking.await.unwrap().unwrap().allowed);
    client.close().await;
    app.stop().await.unwrap();
}
