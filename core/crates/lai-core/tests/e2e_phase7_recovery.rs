//! Phase 7 crash recovery through the real core and SQLite stores: a scheduled `agent_goal` run
//! whose agent task was created with `scheduler_run_id` but whose `scheduled_task_runs.agent_task_id`
//! was not written back before the crash must resume the existing agent task after a restart,
//! never spawn a duplicate.

mod common;

use std::time::Duration;

use common::*;
use lai_contracts::base::Timestamp;
use lai_contracts::components::agent_core::AgentStore;
use lai_contracts::components::scheduler::{
    RetryPolicy, ScheduledTask, SchedulerStore, TaskSpec, TaskStatus, TaskTrigger,
};
use lai_infra_db::SqliteSchedulerStore;
use lai_infra_ipc::IpcClient;
use serde_json::{json, Value};
use uuid::Uuid;

async fn runs_for(client: &IpcClient, id: &str) -> Vec<Value> {
    let runs = ok(
        client,
        "scheduler.runs",
        json!({"task_id": id, "limit": 20}),
    )
    .await;
    runs["runs"].as_array().cloned().unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_recovery_resumes_agent_task_whose_run_link_was_not_written() {
    let tmp = short_tmp();
    let settings = make_settings(tmp.path(), json!({}));
    let first = start(settings.clone()).await;
    // A Mac running this test on battery must still run the recovered slot.
    first
        .settings_service
        .update(
            json!({"scheduler.run_on_battery": true})
                .as_object()
                .unwrap()
                .clone(),
            "test",
        )
        .await
        .unwrap();

    // The first process claimed a slot for an `agent_goal` task and created its agent task with
    // `scheduler_run_id` written in the same INSERT, then died before writing `agent_task_id`
    // back to `scheduled_task_runs`.
    let now = Timestamp::now();
    let mut spec = TaskSpec::new(
        "회복 테스트",
        "agent_goal",
        TaskTrigger {
            interval_seconds: Some(3600),
            ..TaskTrigger::default()
        },
    );
    spec.arguments = json!({"goal": "복구 후 한 번만 이어서 실행"})
        .as_object()
        .unwrap()
        .clone();
    spec.retry = RetryPolicy {
        max_attempts: 2,
        backoff_seconds: 0,
    };
    let store = SqliteSchedulerStore::new(first.database.clone());
    let task = store
        .create_task(ScheduledTask {
            id: Uuid::new_v4(),
            spec,
            status: TaskStatus::Scheduled,
            paused: false,
            next_run_at: Some(now.plus_seconds(3600.0)),
            last_run_at: None,
            attempts: 0,
            last_error: None,
            run_count: 0,
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();
    let slot = task.next_run_at.unwrap();
    let run = store
        .claim_slot(task.id, slot, 2, now)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        run.agent_task_id, None,
        "the run link was never written back"
    );
    let agent_task = first
        .agent_store
        .create(
            None,
            "복구 후 한 번만 이어서 실행".into(),
            vec![],
            5,
            "scheduler".into(),
            Some(run.id),
        )
        .await
        .unwrap();
    assert_eq!(agent_task.scheduler_run_id, Some(run.id));
    drop(store);
    first.stop().await.unwrap();

    // Restart on the same database. `agent.recover()` interrupts the queued task; the scheduler
    // recovers the interrupted run and, because the run row's `agent_task_id` is NULL, finds the
    // existing agent task by `scheduler_run_id`, links it and resumes it.
    let second = start(settings).await;
    let client = connect(&second, "dashboard").await;
    let task_id = task.id.to_string();
    let mut runs = Vec::new();
    for _ in 0..400 {
        runs = runs_for(&client, &task_id).await;
        if runs.first().is_some_and(|r| {
            matches!(
                r["status"].as_str(),
                Some("failed" | "succeeded" | "cancelled")
            )
        }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(runs.len(), 1, "one slot row, never a duplicate: {runs:?}");
    assert_eq!(runs[0]["id"], run.id.to_string());
    assert_eq!(
        runs[0]["attempt"], 2,
        "the interrupted slot was retried: {runs:?}"
    );
    assert_eq!(
        runs[0]["agent_task_id"],
        agent_task.id.to_string(),
        "the recovered link was written back: {runs:?}"
    );
    // No model is loaded in this test, so the resumed agent task ends failed — what matters is
    // that the existing task was resumed (resume_count) and no second agent task exists.
    let tasks = ok(&client, "agent.list", json!({})).await["tasks"].clone();
    let tasks = tasks.as_array().unwrap();
    assert_eq!(
        tasks.len(),
        1,
        "no duplicate agent task was spawned: {tasks:?}"
    );
    assert_eq!(tasks[0]["id"], agent_task.id.to_string());
    assert!(
        tasks[0]["resume_count"].as_i64().unwrap() >= 1,
        "the existing task was resumed: {:?}",
        tasks[0]
    );
    client.close().await;
    second.stop().await.unwrap();
}
