//! Task Scheduler (Phase 7): SQLite slot claims (`UNIQUE(task_id, scheduled_for)` inside
//! `BEGIN IMMEDIATE`) across concurrent callers and restarts, pause/resume/cancel/expiry,
//! retries with backoff, battery and concurrency settings, sleep/wake, crash recovery and
//! agent resume, and notifications/audit.

mod common;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use uuid::Uuid;

use lai_application::governor::{RecordedPressureSource, SystemGovernor};
use lai_application::notifications::NotificationService;
use lai_application::permissions::PermissionService;
use lai_application::scheduler_service::{
    AgentGoalOutcome, AgentGoalRequest, AgentGoalRunner, AgentStartedHook, SchedulerDeps,
    SchedulerService,
};
use lai_application::tasks::TaskRegistry;
use lai_contracts::base::{utc_now, Timestamp};
use lai_contracts::components::native_ui::{
    NewUINotification, NotificationLevel, NotificationOutbox, UINotificationKind,
    UIPushNotification,
};
use lai_contracts::components::permissions::PermissionGrant;
use lai_contracts::components::permissions::PermissionGrantStore;
use lai_contracts::components::scheduler::{
    RetryPolicy, ScheduledTask, SchedulerStore, TaskRunStatus, TaskSpec, TaskStatus, TaskTrigger,
    TaskUpdate,
};
use lai_contracts::config::DatabaseConfig;
use lai_contracts::errors::{ErrorCode, LaiError, LaiResult};
use lai_contracts::lifecycle::Component;
use lai_contracts::storage::{BackupInfo, BackupService};
use lai_contracts::tasks::TaskTracker;
use lai_contracts::{JsonMap, JsonValue};
use lai_infra_db::{SqliteDatabase, SqliteSchedulerStore};

use common::MemAudit;

// --------------------------------------------------------------------------- fakes

#[derive(Default)]
struct MemGrants(Mutex<Vec<PermissionGrant>>);

#[async_trait]
impl PermissionGrantStore for MemGrants {
    async fn add(&self, grant: PermissionGrant) -> LaiResult<()> {
        self.0.lock().unwrap().push(grant);
        Ok(())
    }
    async fn remove(&self, grant_id: Uuid) -> LaiResult<bool> {
        let mut grants = self.0.lock().unwrap();
        let before = grants.len();
        grants.retain(|g| g.id != grant_id);
        Ok(grants.len() != before)
    }
    async fn list(&self) -> LaiResult<Vec<PermissionGrant>> {
        Ok(self.0.lock().unwrap().clone())
    }
}

#[derive(Default)]
struct RecordingOutbox {
    rows: Mutex<Vec<UIPushNotification>>,
    last: AtomicI64,
}

#[async_trait]
impl NotificationOutbox for RecordingOutbox {
    async fn add(
        &self,
        n: NewUINotification,
        now: Timestamp,
        ttl_seconds: i64,
    ) -> LaiResult<UIPushNotification> {
        let seq = self.last.fetch_add(1, Ordering::SeqCst) + 1;
        let note = UIPushNotification {
            seq,
            id: Uuid::new_v4(),
            kind: n.kind,
            level: n.level,
            title: n.title,
            body: n.body,
            approval_id: n.approval_id,
            task_id: n.task_id,
            confirm: n.confirm,
            created_at: now,
            expires_at: now.plus_seconds(ttl_seconds as f64),
            show_system_notification: false,
        };
        self.rows.lock().unwrap().push(note.clone());
        Ok(note)
    }
    async fn pending(
        &self,
        after_seq: i64,
        now: Timestamp,
        limit: i64,
    ) -> LaiResult<Vec<UIPushNotification>> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .filter(|n| n.seq > after_seq && n.expires_at > now)
            .take(limit as usize)
            .cloned()
            .collect())
    }
    async fn mark_delivered(&self, _: Vec<i64>, _: Timestamp) -> LaiResult<()> {
        Ok(())
    }
    async fn ack(&self, _: Vec<i64>, _: Timestamp) -> LaiResult<i64> {
        Ok(0)
    }
    async fn ack_for_approval(&self, _: Uuid, _: Timestamp) -> LaiResult<Vec<i64>> {
        Ok(vec![])
    }
    async fn purge(&self, _: Timestamp) -> LaiResult<i64> {
        Ok(0)
    }
    async fn last_seq(&self) -> LaiResult<i64> {
        Ok(self.last.load(Ordering::SeqCst))
    }
}

impl RecordingOutbox {
    fn notes(&self) -> Vec<UIPushNotification> {
        self.rows.lock().unwrap().clone()
    }
}

struct FakeRunner {
    delay: Duration,
    fail: AtomicBool,
    active: AtomicUsize,
    max_active: AtomicUsize,
    started: Mutex<Vec<AgentGoalRequest>>,
    resumed: Mutex<Vec<Uuid>>,
    /// Stands in for `agent_tasks.scheduler_run_id`: scheduled run id → agent task id.
    agent_tasks: Mutex<HashMap<Uuid, Uuid>>,
    /// Scheduled runs whose agent task the scheduler cancelled on purpose.
    cancelled_runs: Mutex<Vec<Uuid>>,
}

impl FakeRunner {
    fn new(delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            delay,
            fail: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            started: Mutex::new(Vec::new()),
            resumed: Mutex::new(Vec::new()),
            agent_tasks: Mutex::new(HashMap::new()),
            cancelled_runs: Mutex::new(Vec::new()),
        })
    }

    /// Simulates an agent task created for `scheduler_run_id` before a crash, with the run row's
    /// `agent_task_id` never written back.
    fn seed_agent_task(&self, scheduler_run_id: Uuid) -> Uuid {
        let id = Uuid::new_v4();
        self.agent_tasks
            .lock()
            .unwrap()
            .insert(scheduler_run_id, id);
        id
    }

    async fn answer(&self, id: Uuid, resumed: bool) -> AgentGoalOutcome {
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(active, Ordering::SeqCst);
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        self.active.fetch_sub(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            AgentGoalOutcome {
                agent_task_id: id,
                status: "failed".into(),
                answer: None,
                error: Some("the model is not loaded".into()),
                error_code: Some("MODEL_NOT_LOADED".into()),
            }
        } else {
            AgentGoalOutcome {
                agent_task_id: id,
                status: "succeeded".into(),
                answer: Some(if resumed { "resumed" } else { "done" }.into()),
                error: None,
                error_code: None,
            }
        }
    }
}

#[async_trait]
impl AgentGoalRunner for FakeRunner {
    async fn run_goal(
        &self,
        request: AgentGoalRequest,
        on_started: AgentStartedHook,
    ) -> LaiResult<AgentGoalOutcome> {
        let scheduler_run_id = request.scheduler_run_id;
        self.started.lock().unwrap().push(request);
        let id = Uuid::new_v4();
        self.agent_tasks
            .lock()
            .unwrap()
            .insert(scheduler_run_id, id);
        on_started(id).await?;
        Ok(self.answer(id, false).await)
    }

    async fn resume_goal(&self, agent_task_id: Uuid, _actor: &str) -> LaiResult<AgentGoalOutcome> {
        self.resumed.lock().unwrap().push(agent_task_id);
        Ok(self.answer(agent_task_id, true).await)
    }

    async fn agent_task_for_run(&self, scheduler_run_id: Uuid) -> LaiResult<Option<Uuid>> {
        Ok(self
            .agent_tasks
            .lock()
            .unwrap()
            .get(&scheduler_run_id)
            .copied())
    }

    async fn cancel_goal(&self, scheduler_run_id: Uuid, _actor: &str) -> LaiResult<()> {
        self.cancelled_runs.lock().unwrap().push(scheduler_run_id);
        Ok(())
    }
}

struct FlakyBackup {
    calls: AtomicUsize,
    fail_first: usize,
}

#[async_trait]
impl BackupService for FlakyBackup {
    async fn create_backup(&self) -> LaiResult<BackupInfo> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        if n < self.fail_first {
            return Err(LaiError::internal("disk is full"));
        }
        Ok(BackupInfo {
            path: PathBuf::from("/tmp/lai-backup.sqlite3"),
            size_bytes: 4096,
            created_at: utc_now(),
        })
    }
}

// --------------------------------------------------------------------------- fixture

struct Fx {
    _dir: tempfile::TempDir,
    store: Arc<SqliteSchedulerStore>,
    settings: Arc<Mutex<HashMap<String, JsonValue>>>,
    audit: Arc<MemAudit>,
    outbox: Arc<RecordingOutbox>,
    battery: Arc<AtomicBool>,
    service: SchedulerService,
}

impl Fx {
    async fn new(runner: Option<Arc<FakeRunner>>, backup: Option<Arc<FlakyBackup>>) -> Self {
        Self::governed(runner, backup, None).await
    }

    /// With the scheduler's settings read through a Resource Governor (as the core wires it).
    async fn governed(
        runner: Option<Arc<FakeRunner>>,
        backup: Option<Arc<FlakyBackup>>,
        governor: Option<SystemGovernor>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(SqliteDatabase::new(
            dir.path().join("lai.sqlite3"),
            dir.path().join("backups"),
            dir.path().join("quarantine"),
            DatabaseConfig::default(),
        ));
        db.start().await.unwrap();
        let store = Arc::new(SqliteSchedulerStore::new(db.clone()));
        let settings = Arc::new(Mutex::new(HashMap::from([
            ("scheduler.enabled".to_string(), json!(true)),
            ("scheduler.max_concurrent_tasks".to_string(), json!(1)),
            ("scheduler.run_on_battery".to_string(), json!(false)),
            ("ui.show_notifications".to_string(), json!(true)),
            ("permissions.approval_timeout_seconds".to_string(), json!(5)),
        ])));
        let audit = Arc::new(MemAudit::default());
        let tasks = TaskRegistry::new();
        let outbox = Arc::new(RecordingOutbox::default());
        let permissions = Arc::new(PermissionService::new(
            Arc::new(MemGrants::default()),
            audit.clone(),
            tasks.clone(),
            Arc::new(|| 5),
        ));
        let s = settings.clone();
        let raw = move |key: &str| {
            s.lock()
                .unwrap()
                .get(key)
                .cloned()
                .unwrap_or(JsonValue::Null)
        };
        let setting: Arc<dyn Fn(&str) -> JsonValue + Send + Sync> = match governor {
            Some(g) => Arc::new(g.govern(raw)),
            None => Arc::new(raw),
        };
        let notifications = NotificationService::new(outbox.clone(), permissions, setting.clone());
        let battery = Arc::new(AtomicBool::new(false));
        let b = battery.clone();
        let service = SchedulerService::new(SchedulerDeps {
            store: store.clone(),
            settings: setting,
            on_battery: Arc::new(move || b.load(Ordering::SeqCst)),
            backup: backup.as_ref().map(|b| b.clone() as Arc<dyn BackupService>),
            notifications: Some(notifications),
            agent_runner: runner
                .as_ref()
                .map(|r| r.clone() as Arc<dyn AgentGoalRunner>),
            audit: audit.clone(),
            tasks: tasks.clone(),
        });
        Self {
            _dir: dir,
            store,
            settings,
            audit,
            outbox,
            battery,
            service,
        }
    }

    fn set(&self, key: &str, value: JsonValue) {
        self.settings.lock().unwrap().insert(key.to_string(), value);
    }

    async fn wait_task(&self, id: Uuid, status: TaskStatus) -> ScheduledTask {
        for _ in 0..300 {
            if let Some(t) = self.store.get_task(id).await.unwrap() {
                if t.status == status {
                    return t;
                }
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        panic!(
            "timed out waiting for task {id} to become {status:?} (last: {:?})",
            self.store.get_task(id).await.unwrap()
        );
    }

    async fn wait_run(
        &self,
        task_id: Uuid,
        status: TaskRunStatus,
    ) -> lai_contracts::components::scheduler::TaskRun {
        for _ in 0..300 {
            let runs = self.store.list_runs(Some(task_id), 10).await.unwrap();
            if let Some(run) = runs.iter().find(|r| r.status == status) {
                return run.clone();
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        panic!("timed out waiting for run {task_id} to become {status:?}");
    }
}

fn reminder_spec(title: &str, run_at: Timestamp) -> TaskSpec {
    let mut spec = TaskSpec::new(
        title,
        "reminder",
        TaskTrigger {
            run_at: Some(run_at),
            ..TaskTrigger::default()
        },
    );
    spec.arguments = json!({"title": title, "body": "본문"})
        .as_object()
        .unwrap()
        .clone();
    spec
}

// --------------------------------------------------------------------------- tests

#[tokio::test]
async fn create_validates_allowlist_and_arguments() {
    let fx = Fx::new(None, None).await;
    let now = Timestamp::now();
    let task = fx
        .service
        .schedule(reminder_spec("물 마시기", now.plus_seconds(3600.0)), "ui")
        .await
        .unwrap();
    assert_eq!(task.status, TaskStatus::Scheduled);
    assert_eq!(task.spec.kind, "reminder");
    assert!(task.next_run_at.unwrap() > now);
    assert_eq!(task.run_count, 0);
    let listed = fx.service.list_tasks().await.unwrap();
    assert_eq!(listed.len(), 1);

    // unknown kind
    let mut bad = TaskSpec::new(
        "x",
        "shell",
        TaskTrigger {
            interval_seconds: Some(60),
            ..TaskTrigger::default()
        },
    );
    bad.arguments = json!({"command": "id"}).as_object().unwrap().clone();
    let err = fx.service.schedule(bad, "ui").await.unwrap_err();
    assert_eq!(err.code, ErrorCode::ValidationFailed);

    // invalid arguments for an allowlisted kind
    let mut bad = TaskSpec::new(
        "x",
        "reminder",
        TaskTrigger {
            interval_seconds: Some(60),
            ..TaskTrigger::default()
        },
    );
    bad.arguments = json!({"title": "", "body": "x"})
        .as_object()
        .unwrap()
        .clone();
    let err = fx.service.schedule(bad, "ui").await.unwrap_err();
    assert_eq!(err.code, ErrorCode::ValidationFailed);

    // run_at in the past
    let err = fx
        .service
        .schedule(reminder_spec("past", now), "ui")
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ValidationFailed);

    // trigger with two kinds set, or none
    let mut two = TaskSpec::new(
        "x",
        "backup",
        TaskTrigger {
            interval_seconds: Some(60),
            cron: Some("0 9 * * *".into()),
            ..TaskTrigger::default()
        },
    );
    two.arguments = JsonMap::new();
    assert_eq!(
        fx.service.schedule(two, "ui").await.unwrap_err().code,
        ErrorCode::ValidationFailed
    );
    let mut none = TaskSpec::new("x", "backup", TaskTrigger::default());
    none.arguments = JsonMap::new();
    assert_eq!(
        fx.service.schedule(none, "ui").await.unwrap_err().code,
        ErrorCode::ValidationFailed
    );

    // bad cron expression is refused
    let mut bad_cron = TaskSpec::new(
        "x",
        "backup",
        TaskTrigger {
            cron: Some("61 * * * *".into()),
            ..TaskTrigger::default()
        },
    );
    bad_cron.arguments = JsonMap::new();
    assert_eq!(
        fx.service.schedule(bad_cron, "ui").await.unwrap_err().code,
        ErrorCode::ValidationFailed
    );

    // idempotency key: second create is CONFLICT and points at the first
    let mut spec = reminder_spec("한 번만", now.plus_seconds(3600.0));
    spec.idempotency_key = Some("once".into());
    let first = fx.service.schedule(spec.clone(), "ui").await.unwrap();
    let err = fx.service.schedule(spec, "ui").await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    assert_eq!(err.details["task_id"], first.id.to_string());

    // cron schedule in a timezone computes the next matching instant
    let mut cron = TaskSpec::new(
        "연말",
        "backup",
        TaskTrigger {
            cron: Some("0 0 1 1 *".into()),
            timezone: "UTC".into(),
            ..TaskTrigger::default()
        },
    );
    cron.arguments = JsonMap::new();
    let cron_task = fx.service.schedule(cron, "ui").await.unwrap();
    let next = cron_task.next_run_at.unwrap();
    let local = next.to_wire();
    assert!(local.ends_with("-01-01T00:00:00Z"), "{local}");
}

#[tokio::test]
async fn update_pause_resume_and_cancel() {
    let fx = Fx::new(None, None).await;
    let now = Timestamp::now();
    let task = fx
        .service
        .schedule(reminder_spec("알림", now.plus_seconds(3600.0)), "ui")
        .await
        .unwrap();

    // pause via scheduler.update
    let paused = fx
        .service
        .update(
            TaskUpdate {
                task_id: task.id,
                paused: Some(true),
                ..TaskUpdate::default()
            },
            "ui",
        )
        .await
        .unwrap();
    assert!(paused.paused && !paused.spec.enabled);
    assert_eq!(paused.status, TaskStatus::Paused);
    // a paused task never claims its slot
    let slot = task.next_run_at.unwrap();
    assert!(fx
        .store
        .claim_slot(task.id, slot, 3, Timestamp::now())
        .await
        .unwrap()
        .is_none());

    // resume: a repeating task whose next time passed gets a fresh future slot
    let mut interval = TaskSpec::new(
        "반복",
        "backup",
        TaskTrigger {
            interval_seconds: Some(3600),
            ..TaskTrigger::default()
        },
    );
    interval.arguments = JsonMap::new();
    let rep = fx.service.schedule(interval, "ui").await.unwrap();
    fx.service
        .update(
            TaskUpdate {
                task_id: rep.id,
                paused: Some(true),
                ..TaskUpdate::default()
            },
            "ui",
        )
        .await
        .unwrap();
    let resumed = fx
        .service
        .update(
            TaskUpdate {
                task_id: rep.id,
                paused: Some(false),
                ..TaskUpdate::default()
            },
            "ui",
        )
        .await
        .unwrap();
    assert!(!resumed.paused && resumed.spec.enabled);
    assert_eq!(resumed.status, TaskStatus::Scheduled);
    assert!(resumed.next_run_at.unwrap() > Timestamp::now());

    // disagreement between enabled and paused is refused
    assert_eq!(
        fx.service
            .update(
                TaskUpdate {
                    task_id: rep.id,
                    enabled: Some(false),
                    paused: Some(false),
                    ..TaskUpdate::default()
                },
                "ui"
            )
            .await
            .unwrap_err()
            .code,
        ErrorCode::ValidationFailed
    );

    // change name, priority, arguments, trigger
    let updated = fx
        .service
        .update(
            TaskUpdate {
                task_id: task.id,
                name: Some("새 이름".into()),
                priority: Some(5),
                arguments: Some(
                    json!({"title": "바뀐 제목", "body": ""})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
                trigger: Some(TaskTrigger {
                    run_at: Some(Timestamp::now().plus_seconds(7200.0)),
                    ..TaskTrigger::default()
                }),
                ..TaskUpdate::default()
            },
            "ui",
        )
        .await
        .unwrap();
    assert_eq!(updated.spec.name, "새 이름");
    assert_eq!(updated.spec.priority, 5);
    assert_eq!(updated.spec.arguments["title"], "바뀐 제목");

    // invalid arguments are refused and leave the task unchanged
    let err = fx
        .service
        .update(
            TaskUpdate {
                task_id: task.id,
                arguments: Some(
                    json!({"title": "x", "command": "id"})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
                ..TaskUpdate::default()
            },
            "ui",
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ValidationFailed);

    // cancel: never runs again, next_run_at cleared; cancel is idempotent
    let cancelled = fx.service.cancel(task.id, "ui").await.unwrap();
    assert_eq!(cancelled.status, TaskStatus::Cancelled);
    assert!(cancelled.next_run_at.is_none());
    assert!(!cancelled.spec.enabled);
    assert_eq!(
        fx.service.cancel(task.id, "ui").await.unwrap().status,
        TaskStatus::Cancelled
    );
    let err = fx
        .service
        .update(
            TaskUpdate {
                task_id: task.id,
                name: Some("x".into()),
                ..TaskUpdate::default()
            },
            "ui",
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    let err = fx.service.cancel(Uuid::new_v4(), "ui").await.unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
    assert!(fx.audit.of_type("scheduler.cancel").len() >= 1);
}

#[tokio::test]
async fn slot_claim_is_unique_across_concurrent_connections() {
    // Two connections on the same database file stand in for two processes (or a restart):
    // eight simultaneous claimers race for one slot inside BEGIN IMMEDIATE.
    let fx = Fx::new(None, None).await;
    let db2 = Arc::new(SqliteDatabase::new(
        fx._dir.path().join("lai.sqlite3"),
        fx._dir.path().join("backups"),
        fx._dir.path().join("quarantine"),
        DatabaseConfig::default(),
    ));
    db2.start().await.unwrap();
    let store2 = Arc::new(SqliteSchedulerStore::new(db2.clone()));
    let now = Timestamp::now();
    let mut spec = reminder_spec("동시 클레임", now.plus_seconds(3600.0));
    spec.idempotency_key = Some("race".into());
    let task = fx.service.schedule(spec, "ui").await.unwrap();
    let slot = task.next_run_at.unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(8));
    let mut handles = Vec::new();
    for i in 0..8 {
        let store: Arc<dyn lai_contracts::components::scheduler::SchedulerStore> = if i % 2 == 0 {
            fx.store.clone()
        } else {
            store2.clone()
        };
        let barrier = barrier.clone();
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            store.claim_slot(task.id, slot, 3, now).await.unwrap()
        }));
    }
    let mut winners = 0;
    for h in handles {
        if h.await.unwrap().is_some() {
            winners += 1;
        }
    }
    assert_eq!(winners, 1, "exactly one caller may claim a slot");
    let runs = fx.store.list_runs(Some(task.id), 10).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].attempt, 1);
    // claiming again after a simulated restart does nothing
    db2.stop().await.unwrap();
    assert!(fx
        .store
        .claim_slot(task.id, slot, 3, Timestamp::now())
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn due_reminder_runs_once_and_notifies() {
    let fx = Fx::new(None, None).await;
    let spec = reminder_spec("물 마시기", Timestamp::now().plus_seconds(0.15));
    let task = fx.service.schedule(spec, "ui").await.unwrap();
    fx.service.start().await.unwrap();
    fx.service.kick();
    let run = fx.wait_run(task.id, TaskRunStatus::Succeeded).await;
    assert_eq!(run.attempt, 1);
    assert_eq!(run.result["notified"], true);
    assert_eq!(run.result["title"], "물 마시기");
    let done = fx.wait_task(task.id, TaskStatus::Succeeded).await;
    assert_eq!(done.run_count, 1);
    assert_eq!(done.next_run_at, None);
    assert_eq!(done.attempts, 1);
    assert!(fx
        .outbox
        .notes()
        .iter()
        .any(|n| n.title == "물 마시기" && n.kind == UINotificationKind::System));
    let audit = fx.audit.of_type("scheduler.run");
    assert!(audit.iter().any(|e| e.details["status"] == "succeeded"));
    // running the same slot again is impossible
    let slot = run.scheduled_for;
    assert!(fx
        .store
        .claim_slot(task.id, slot, 3, Timestamp::now())
        .await
        .unwrap()
        .is_none());
    fx.service.stop().await.unwrap();
}

#[tokio::test]
async fn disabled_scheduler_runs_nothing_until_enabled() {
    let fx = Fx::new(None, None).await;
    fx.set("scheduler.enabled", json!(false));
    let task = fx
        .service
        .schedule(
            reminder_spec("꺼짐", Timestamp::now().plus_seconds(0.1)),
            "ui",
        )
        .await
        .unwrap();
    fx.service.start().await.unwrap();
    fx.service.kick();
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(fx
        .store
        .list_runs(Some(task.id), 10)
        .await
        .unwrap()
        .is_empty());
    let still = fx.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(still.status, TaskStatus::Scheduled);

    fx.set("scheduler.enabled", json!(true));
    fx.service
        .settings_changed(&["scheduler.enabled".to_string()]);
    fx.wait_run(task.id, TaskRunStatus::Succeeded).await;
    fx.service.stop().await.unwrap();
}

#[tokio::test]
async fn expiry_cancels_a_task_instead_of_running_it() {
    let fx = Fx::new(None, None).await;
    let mut spec = reminder_spec("만료", Timestamp::now().plus_seconds(3600.0));
    spec.expires_at = Some(Timestamp::now().plus_seconds(0.08));
    let task = fx.service.schedule(spec, "ui").await.unwrap();
    fx.service.start().await.unwrap();
    fx.service.kick();
    let expired = fx.wait_task(task.id, TaskStatus::Cancelled).await;
    assert_eq!(expired.last_error.as_deref(), Some("expired"));
    assert!(expired.next_run_at.is_none());
    assert!(!expired.spec.enabled);
    assert!(fx
        .store
        .list_runs(Some(task.id), 10)
        .await
        .unwrap()
        .is_empty());
    let audit = fx.audit.of_type("scheduler.cancel");
    assert!(audit.iter().any(|e| e.details["reason"] == "expired"));
    fx.service.stop().await.unwrap();
}

#[tokio::test]
async fn battery_skips_recurring_slots_and_holds_one_shot_tasks() {
    let fx = Fx::new(None, None).await;
    fx.battery.store(true, Ordering::SeqCst);
    // recurring task, due every second
    let mut interval = TaskSpec::new(
        "배터리 반복",
        "backup",
        TaskTrigger {
            interval_seconds: Some(1),
            ..TaskTrigger::default()
        },
    );
    interval.arguments = JsonMap::new();
    let rep = fx.service.schedule(interval, "ui").await.unwrap();
    // one-shot task
    let once = fx
        .service
        .schedule(
            reminder_spec("배터리 일회", Timestamp::now().plus_seconds(0.15)),
            "ui",
        )
        .await
        .unwrap();
    fx.service.start().await.unwrap();
    fx.service.kick();
    let skipped = fx.wait_run(rep.id, TaskRunStatus::Skipped).await;
    assert_eq!(skipped.error.as_deref(), Some("battery"));
    // the recurring task moved to its next slot, the one-shot task is waiting (not claimed)
    let rep_now = fx.store.get_task(rep.id).await.unwrap().unwrap();
    assert_eq!(rep_now.status, TaskStatus::Scheduled);
    // Compared with the skipped slot, not the clock: on a slow machine the next one-second slot
    // may already be due again by the time this reads the task.
    assert!(rep_now.next_run_at.unwrap() > skipped.scheduled_for);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(fx
        .store
        .list_runs(Some(once.id), 10)
        .await
        .unwrap()
        .is_empty());
    let once_now = fx.store.get_task(once.id).await.unwrap().unwrap();
    assert_eq!(once_now.status, TaskStatus::Scheduled);

    // back on power (or run_on_battery): the held one-shot task runs
    fx.battery.store(false, Ordering::SeqCst);
    fx.set("scheduler.run_on_battery", json!(true));
    fx.service.kick();
    fx.wait_run(once.id, TaskRunStatus::Succeeded).await;
    let audit = fx.audit.of_type("scheduler.run");
    assert!(audit
        .iter()
        .any(|e| e.details["status"] == "skipped" && e.details["reason"] == "battery"));
    fx.service.stop().await.unwrap();
}

#[tokio::test]
async fn retries_the_same_slot_row_with_backoff_then_succeeds() {
    let backup = Arc::new(FlakyBackup {
        calls: AtomicUsize::new(0),
        fail_first: 1,
    });
    let fx = Fx::new(None, Some(backup.clone())).await;
    let mut spec = TaskSpec::new(
        "백업",
        "backup",
        TaskTrigger {
            run_at: Some(Timestamp::now().plus_seconds(0.12)),
            ..TaskTrigger::default()
        },
    );
    spec.retry = lai_contracts::components::scheduler::RetryPolicy {
        max_attempts: 2,
        backoff_seconds: 0,
    };
    let task = fx.service.schedule(spec, "ui").await.unwrap();
    fx.service.start().await.unwrap();
    fx.service.kick();
    let run = fx.wait_run(task.id, TaskRunStatus::Succeeded).await;
    assert_eq!(run.attempt, 2);
    let done = fx.wait_task(task.id, TaskStatus::Succeeded).await;
    assert_eq!(done.run_count, 1, "one successful execution");
    assert_eq!(done.attempts, 2);
    assert_eq!(done.last_error, None);
    // still one row for the slot
    let runs = fx.store.list_runs(Some(task.id), 10).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(backup.calls.load(Ordering::SeqCst), 2);
    let failed = fx.audit.of_type("scheduler.failed");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].details["will_retry"], true);
    assert_eq!(failed[0].details["attempt"], 1);
    fx.service.stop().await.unwrap();
}

#[tokio::test]
async fn final_failure_notifies_and_audits() {
    let backup = Arc::new(FlakyBackup {
        calls: AtomicUsize::new(0),
        fail_first: 10,
    });
    let fx = Fx::new(None, Some(backup)).await;
    let mut spec = TaskSpec::new(
        "고장난 백업",
        "backup",
        TaskTrigger {
            run_at: Some(Timestamp::now().plus_seconds(0.1)),
            ..TaskTrigger::default()
        },
    );
    spec.retry = lai_contracts::components::scheduler::RetryPolicy {
        max_attempts: 2,
        backoff_seconds: 0,
    };
    let task = fx.service.schedule(spec, "ui").await.unwrap();
    fx.service.start().await.unwrap();
    fx.service.kick();
    // The task first: its run is also `failed` for a moment before the second attempt.
    let failed_task = fx.wait_task(task.id, TaskStatus::Failed).await;
    let run = fx.wait_run(task.id, TaskRunStatus::Failed).await;
    assert_eq!(run.attempt, 2, "two attempts on the one slot row");
    assert!(run.error.as_deref().unwrap().contains("disk is full"));
    assert_eq!(failed_task.run_count, 1);
    assert!(failed_task.next_run_at.is_none());
    assert!(failed_task
        .last_error
        .as_deref()
        .unwrap()
        .contains("disk is full"));
    let notes = fx.outbox.notes();
    let alert = notes
        .iter()
        .find(|n| n.title == "Scheduled task failed")
        .expect("failure notification");
    assert_eq!(alert.level, NotificationLevel::Error);
    assert!(alert.body.contains("고장난 백업"));
    assert_eq!(alert.task_id, Some(task.id));
    let failed_events = fx.audit.of_type("scheduler.failed");
    assert!(failed_events
        .iter()
        .any(|e| e.details["will_retry"] == true));
    assert!(failed_events
        .iter()
        .any(|e| e.details["will_retry"] == false));
    assert_eq!(
        fx.store.list_runs(Some(task.id), 10).await.unwrap().len(),
        1
    );
    fx.service.stop().await.unwrap();
}

#[tokio::test]
async fn max_concurrent_tasks_serializes_execution() {
    let runner = FakeRunner::new(Duration::from_millis(120));
    let fx = Fx::new(Some(runner.clone()), None).await;
    let now = Timestamp::now();
    let mut specs = Vec::new();
    for i in 0..2 {
        let mut spec = TaskSpec::new(
            format!("에이전트 {i}"),
            "agent_goal",
            TaskTrigger {
                run_at: Some(now.plus_seconds(0.1)),
                ..TaskTrigger::default()
            },
        );
        spec.arguments = json!({"goal": format!("목표 {i}")})
            .as_object()
            .unwrap()
            .clone();
        specs.push(fx.service.schedule(spec, "ui").await.unwrap());
    }
    fx.service.start().await.unwrap();
    fx.service.kick();
    for t in &specs {
        fx.wait_run(t.id, TaskRunStatus::Succeeded).await;
    }
    assert_eq!(
        runner.max_active.load(Ordering::SeqCst),
        1,
        "only one run at a time"
    );
    let started = runner.started.lock().unwrap().clone();
    assert_eq!(started.len(), 2);
    for run_req in &started {
        assert_eq!(run_req.actor, "scheduler");
    }
    // the agent task id was persisted on the run row, and the run id was passed to the runner
    for t in &specs {
        let runs = fx.store.list_runs(Some(t.id), 10).await.unwrap();
        let agent_task_id = runs[0].agent_task_id.expect("agent task id persisted");
        assert_eq!(runs[0].result["answer"], "done");
        let started = runner.started.lock().unwrap();
        let request = started
            .iter()
            .find(|r| r.scheduler_run_id == runs[0].id)
            .expect("the runner was given the run row id as scheduler_run_id");
        assert_eq!(
            runner.agent_tasks.lock().unwrap()[&request.scheduler_run_id],
            agent_task_id
        );
    }
    fx.service.stop().await.unwrap();
}

#[tokio::test]
async fn sleep_holds_runs_until_wake_and_never_duplicates() {
    let fx = Fx::new(None, None).await;
    let task = fx
        .service
        .schedule(
            reminder_spec("잠든 동안", Timestamp::now().plus_seconds(0.1)),
            "ui",
        )
        .await
        .unwrap();
    fx.service.start().await.unwrap();
    fx.service.kick();
    tokio::time::sleep(Duration::from_millis(20)).await;
    fx.service.on_sleep();
    fx.service.kick();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        fx.store
            .list_runs(Some(task.id), 10)
            .await
            .unwrap()
            .is_empty(),
        "sleep holds runs"
    );
    fx.service.on_wake();
    fx.wait_run(task.id, TaskRunStatus::Succeeded).await;
    fx.wait_task(task.id, TaskStatus::Succeeded).await;
    // waking again cannot run the slot a second time
    fx.service.kick();
    fx.service.on_sleep();
    fx.service.on_wake();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        fx.store.list_runs(Some(task.id), 10).await.unwrap().len(),
        1
    );
    fx.service.stop().await.unwrap();
}

#[tokio::test]
async fn restart_recovery_retries_interrupted_run_and_resumes_the_agent_task() {
    // First "process": the run was claimed and its agent task id stored, then the core died.
    let runner1 = FakeRunner::new(Duration::ZERO);
    let fx = Fx::new(Some(runner1), None).await;
    let now = Timestamp::now();
    let mut spec = TaskSpec::new(
        "에이전트 예약",
        "agent_goal",
        TaskTrigger {
            interval_seconds: Some(3600),
            ..TaskTrigger::default()
        },
    );
    spec.arguments = json!({"goal": "긴 작업"}).as_object().unwrap().clone();
    spec.retry = lai_contracts::components::scheduler::RetryPolicy {
        max_attempts: 3,
        backoff_seconds: 0,
    };
    let task = fx.service.schedule(spec, "ui").await.unwrap();
    let slot = task.next_run_at.unwrap();
    let run = fx
        .store
        .claim_slot(task.id, slot, 3, now)
        .await
        .unwrap()
        .unwrap();
    let agent_task_id = Uuid::new_v4();
    fx.store
        .set_run_agent_task(run.id, agent_task_id)
        .await
        .unwrap();

    // Restart: a new service over the same database recovers, then retries the same slot row.
    let runner2 = FakeRunner::new(Duration::ZERO);
    let s = fx.settings.clone();
    let setting = Arc::new(move |key: &str| {
        s.lock()
            .unwrap()
            .get(key)
            .cloned()
            .unwrap_or(JsonValue::Null)
    });
    let service2 = SchedulerService::new(SchedulerDeps {
        store: fx.store.clone(),
        settings: setting,
        on_battery: Arc::new(|| false),
        backup: None,
        notifications: None,
        agent_runner: Some(runner2.clone()),
        audit: fx.audit.clone(),
        tasks: TaskRegistry::new(),
    });
    service2.recover().await.unwrap();
    let recovered = fx.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(recovered.status, TaskStatus::Scheduled);
    assert_eq!(recovered.attempts, 1);
    assert_eq!(
        recovered.last_error.as_deref(),
        Some("interrupted: the core restarted")
    );
    service2.start().await.unwrap();
    service2.kick();
    let finished = fx.wait_run(task.id, TaskRunStatus::Succeeded).await;
    assert_eq!(
        finished.id, run.id,
        "the same slot row is retried, never a second row"
    );
    assert_eq!(finished.attempt, 2);
    assert_eq!(finished.agent_task_id, Some(agent_task_id));
    // the interrupted agent task was resumed, not started from scratch
    assert!(runner2.started.lock().unwrap().is_empty());
    assert_eq!(*runner2.resumed.lock().unwrap(), vec![agent_task_id]);
    let done = service2
        .list_tasks()
        .await
        .unwrap()
        .into_iter()
        .find(|t| t.id == task.id)
        .unwrap();
    assert_eq!(
        done.status,
        TaskStatus::Scheduled,
        "recurring task moves to its next slot"
    );
    assert_eq!(done.run_count, 1);
    assert!(done.next_run_at.unwrap() > Timestamp::now());
    assert_eq!(
        fx.store.list_runs(Some(task.id), 10).await.unwrap().len(),
        1
    );
    service2.stop().await.unwrap();
}

#[tokio::test]
async fn recovery_fails_a_run_with_no_attempts_left() {
    let fx = Fx::new(Some(FakeRunner::new(Duration::ZERO)), None).await;
    let now = Timestamp::now();
    let mut spec = TaskSpec::new(
        "마지막 시도",
        "backup",
        TaskTrigger {
            run_at: Some(now.plus_seconds(3600.0)),
            ..TaskTrigger::default()
        },
    );
    spec.arguments = JsonMap::new();
    spec.retry = lai_contracts::components::scheduler::RetryPolicy {
        max_attempts: 1,
        backoff_seconds: 0,
    };
    let task = fx.service.schedule(spec, "ui").await.unwrap();
    let slot = task.next_run_at.unwrap();
    fx.store
        .claim_slot(task.id, slot, 1, now)
        .await
        .unwrap()
        .unwrap();
    fx.service.recover().await.unwrap();
    let failed = fx.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(failed.status, TaskStatus::Failed);
    assert!(failed
        .last_error
        .as_deref()
        .unwrap()
        .contains("interrupted"));
    let runs = fx.store.list_runs(Some(task.id), 10).await.unwrap();
    assert_eq!(runs[0].status, TaskRunStatus::Failed);
    assert!(fx
        .outbox
        .notes()
        .iter()
        .any(|n| n.title == "Scheduled task failed"));
}

#[tokio::test]
async fn restart_recovery_finds_and_resumes_the_agent_task_by_scheduler_run_id() {
    // First "process": the run was claimed and its agent task was created with `scheduler_run_id`
    // (atomically with the task row), then the core died before writing `agent_task_id` back to
    // `scheduled_task_runs` (the run row still has NULL).
    let runner = FakeRunner::new(Duration::ZERO);
    let fx = Fx::new(Some(runner.clone()), None).await;
    let now = Timestamp::now();
    let mut spec = TaskSpec::new(
        "링크 없는 회복",
        "agent_goal",
        TaskTrigger {
            interval_seconds: Some(3600),
            ..TaskTrigger::default()
        },
    );
    spec.arguments = json!({"goal": "긴 작업"}).as_object().unwrap().clone();
    spec.retry = RetryPolicy {
        max_attempts: 3,
        backoff_seconds: 0,
    };
    let task = fx.service.schedule(spec, "ui").await.unwrap();
    let slot = task.next_run_at.unwrap();
    let run = fx
        .store
        .claim_slot(task.id, slot, 3, now)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        run.agent_task_id, None,
        "the run link was never written back"
    );
    let existing = runner.seed_agent_task(run.id);

    // Restart: a new service over the same database recovers the interrupted run and retries the
    // same slot row. `scheduled_task_runs.agent_task_id` is still NULL, so recovery must find the
    // existing agent task by `scheduler_run_id` and link/resume it instead of spawning a duplicate.
    let s = fx.settings.clone();
    let setting = Arc::new(move |key: &str| {
        s.lock()
            .unwrap()
            .get(key)
            .cloned()
            .unwrap_or(JsonValue::Null)
    });
    let service2 = SchedulerService::new(SchedulerDeps {
        store: fx.store.clone(),
        settings: setting,
        on_battery: Arc::new(|| false),
        backup: None,
        notifications: None,
        agent_runner: Some(runner.clone()),
        audit: fx.audit.clone(),
        tasks: TaskRegistry::new(),
    });
    service2.recover().await.unwrap();
    service2.start().await.unwrap();
    service2.kick();
    let finished = fx.wait_run(task.id, TaskRunStatus::Succeeded).await;
    assert_eq!(
        finished.id, run.id,
        "the same slot row is retried, never a second row"
    );
    assert_eq!(finished.attempt, 2);
    assert_eq!(
        finished.agent_task_id,
        Some(existing),
        "the recovered link is written back"
    );
    assert_eq!(finished.result["answer"], "resumed");
    // No duplicate agent task was spawned: the existing one was linked and resumed.
    assert!(runner.started.lock().unwrap().is_empty());
    assert_eq!(*runner.resumed.lock().unwrap(), vec![existing]);
    assert_eq!(
        fx.store.list_runs(Some(task.id), 10).await.unwrap().len(),
        1
    );
    service2.stop().await.unwrap();
}

#[tokio::test]
async fn dashboard_cancel_stops_a_running_scheduled_task() {
    let runner = FakeRunner::new(Duration::from_secs(30));
    let fx = Fx::new(Some(runner.clone()), None).await;
    let now = Timestamp::now();
    let mut spec = TaskSpec::new(
        "긴 작업",
        "agent_goal",
        TaskTrigger {
            run_at: Some(now.plus_seconds(0.1)),
            ..TaskTrigger::default()
        },
    );
    spec.arguments = json!({"goal": "오래 걸리는 일"})
        .as_object()
        .unwrap()
        .clone();
    let task = fx.service.schedule(spec, "ui").await.unwrap();
    fx.service.start().await.unwrap();
    fx.service.kick();

    // The running scheduled task shows up in the dashboard registry as cancellable.
    let mut listed = Vec::new();
    for _ in 0..200 {
        listed = TaskTracker::list(&fx.service);
        if listed
            .iter()
            .any(|t| t.kind == lai_contracts::tasks::TaskKind::ScheduledTask)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let entry = listed
        .iter()
        .find(|t| {
            t.kind == lai_contracts::tasks::TaskKind::ScheduledTask && t.title.contains("긴 작업")
        })
        .cloned()
        .expect("the scheduled task is listed in the dashboard registry");
    assert!(
        entry.cancellable,
        "a running scheduled task must be cancellable"
    );

    // Cancelling it through the registry (what the dashboard does) cancels the run.
    assert!(TaskTracker::cancel(&fx.service, entry.id).await);
    let cancelled = fx.wait_run(task.id, TaskRunStatus::Cancelled).await;
    assert_eq!(cancelled.attempt, 1);
    assert!(cancelled
        .error
        .as_deref()
        .unwrap_or("")
        .contains("cancelled"));
    let done = fx.wait_task(task.id, TaskStatus::Cancelled).await;
    assert_eq!(done.status, TaskStatus::Cancelled);
    // The registry entry is removed once the run has settled.
    for _ in 0..100 {
        if TaskTracker::list(&fx.service).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(TaskTracker::list(&fx.service).is_empty());
    assert_eq!(runner.started.lock().unwrap().len(), 1, "never duplicated");
    // Cancelling the scheduled run cancels its agent task too.
    assert_eq!(*runner.cancelled_runs.lock().unwrap(), vec![cancelled.id]);
    fx.service.stop().await.unwrap();
}

fn long_goal(name: &str, max_runtime_seconds: i64) -> TaskSpec {
    let mut spec = TaskSpec::new(
        name,
        "agent_goal",
        TaskTrigger {
            run_at: Some(Timestamp::now().plus_seconds(0.1)),
            ..TaskTrigger::default()
        },
    );
    spec.arguments = json!({"goal": "오래 걸리는 일"})
        .as_object()
        .unwrap()
        .clone();
    spec.max_runtime_seconds = max_runtime_seconds;
    spec
}

#[tokio::test]
async fn a_core_stop_leaves_the_agent_task_to_be_resumed() {
    let runner = FakeRunner::new(Duration::from_secs(30));
    let fx = Fx::new(Some(runner.clone()), None).await;
    let task = fx
        .service
        .schedule(long_goal("멈출 작업", 3600), "ui")
        .await
        .unwrap();
    fx.service.start().await.unwrap();
    fx.service.kick();
    let run = fx.wait_run(task.id, TaskRunStatus::Running).await;
    for _ in 0..200 {
        if runner.agent_tasks.lock().unwrap().contains_key(&run.id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Stopping the core is not a cancel: the agent task is not cancelled and the run row stays
    // `running`, so the next start recovers it as interrupted and resumes the same agent task.
    fx.service.stop().await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        runner.cancelled_runs.lock().unwrap().is_empty(),
        "a stop must not cancel the agent task"
    );
    let runs = fx.store.list_runs(Some(task.id), 10).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, TaskRunStatus::Running);
}

#[tokio::test]
async fn going_over_the_runtime_limit_cancels_the_agent_task() {
    let runner = FakeRunner::new(Duration::from_secs(30));
    let fx = Fx::new(Some(runner.clone()), None).await;
    let task = fx
        .service
        .schedule(long_goal("느린 작업", 1), "ui")
        .await
        .unwrap();
    fx.service.start().await.unwrap();
    fx.service.kick();
    let failed = fx.wait_run(task.id, TaskRunStatus::Failed).await;
    assert!(
        failed
            .error
            .as_deref()
            .unwrap_or("")
            .contains("max_runtime_seconds"),
        "{failed:?}"
    );
    assert_eq!(*runner.cancelled_runs.lock().unwrap(), vec![failed.id]);
    fx.service.stop().await.unwrap();
}

#[tokio::test]
async fn update_can_clear_expires_at() {
    let fx = Fx::new(None, None).await;
    let mut spec = reminder_spec("만료 지우기", Timestamp::now().plus_seconds(3600.0));
    spec.expires_at = Some(Timestamp::now().plus_seconds(1800.0));
    let task = fx.service.schedule(spec, "ui").await.unwrap();
    assert!(task.spec.expires_at.is_some());

    // An update that does not mention expiry keeps it.
    let kept = fx
        .service
        .update(
            TaskUpdate {
                task_id: task.id,
                priority: Some(4),
                ..TaskUpdate::default()
            },
            "ui",
        )
        .await
        .unwrap();
    assert!(kept.spec.expires_at.is_some());

    // `clear_expires_at: true` removes the stored expiry.
    let cleared = fx
        .service
        .update(
            TaskUpdate {
                task_id: task.id,
                clear_expires_at: true,
                ..TaskUpdate::default()
            },
            "ui",
        )
        .await
        .unwrap();
    assert_eq!(cleared.spec.expires_at, None);
    assert_eq!(
        fx.store
            .get_task(task.id)
            .await
            .unwrap()
            .unwrap()
            .spec
            .expires_at,
        None
    );

    // Setting it again and clearing with an explicit `null` patch also works.
    let reset = fx
        .service
        .update(
            TaskUpdate {
                task_id: task.id,
                expires_at: Some(Some(Timestamp::now().plus_seconds(3600.0))),
                ..TaskUpdate::default()
            },
            "ui",
        )
        .await
        .unwrap();
    assert!(reset.spec.expires_at.is_some());
    let null_cleared = fx
        .service
        .update(
            TaskUpdate {
                task_id: task.id,
                expires_at: Some(None),
                ..TaskUpdate::default()
            },
            "ui",
        )
        .await
        .unwrap();
    assert_eq!(null_cleared.spec.expires_at, None);

    // A timestamp and clear_expires_at together are refused.
    let err = fx
        .service
        .update(
            TaskUpdate {
                task_id: task.id,
                clear_expires_at: true,
                expires_at: Some(Some(Timestamp::now().plus_seconds(600.0))),
                ..TaskUpdate::default()
            },
            "ui",
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ValidationFailed);
}

// --------------------------------------------------------------------------- resource governor

/// Two agent tasks, `scheduler.max_concurrent_tasks` = 4, the governor at `level`: how many ran
/// at the same time.
async fn concurrency_under(level_sample: Option<&str>) -> usize {
    use lai_contracts::components::governor::{PressureSample, PressureSource, ThermalState};
    let dir = tempfile::tempdir().unwrap();
    let trace = dir.path().join("trace.jsonl");
    let sample = match level_sample {
        Some("serious") => PressureSample {
            thermal_state: ThermalState::Serious,
            ..PressureSample::calm()
        },
        _ => PressureSample::calm(),
    };
    std::fs::write(&trace, serde_json::to_string(&sample).unwrap()).unwrap();
    let governor = SystemGovernor::new(
        Some(Arc::new(RecordedPressureSource::new(&trace)) as Arc<dyn PressureSource>),
        Arc::new(|| true),
        Duration::from_secs(60),
        None,
    );
    for _ in 0..3 {
        governor.sample_once().await.unwrap();
    }
    let runner = FakeRunner::new(Duration::from_millis(200));
    let fx = Fx::governed(Some(runner.clone()), None, Some(governor)).await;
    fx.set("scheduler.max_concurrent_tasks", json!(4));
    let now = Timestamp::now();
    let mut specs = Vec::new();
    for i in 0..2 {
        let mut spec = TaskSpec::new(
            format!("에이전트 {i}"),
            "agent_goal",
            TaskTrigger {
                run_at: Some(now.plus_seconds(0.1)),
                ..TaskTrigger::default()
            },
        );
        spec.arguments = json!({"goal": format!("목표 {i}")})
            .as_object()
            .unwrap()
            .clone();
        specs.push(fx.service.schedule(spec, "ui").await.unwrap());
    }
    fx.service.start().await.unwrap();
    fx.service.kick();
    for t in &specs {
        fx.wait_run(t.id, TaskRunStatus::Succeeded).await;
    }
    fx.service.stop().await.unwrap();
    runner.max_active.load(Ordering::SeqCst)
}

#[tokio::test]
async fn the_governor_lowers_scheduler_concurrency_under_pressure() {
    // NOMINAL: the user's 4 stands, both tasks run together.
    assert_eq!(concurrency_under(None).await, 2);
    // CONSTRAINED (thermal serious, three samples): one at a time, and both still finish.
    assert_eq!(concurrency_under(Some("serious")).await, 1);
}

#[tokio::test]
async fn engine_off_holds_agent_runs_but_not_reminders() {
    let runner = FakeRunner::new(Duration::from_millis(10));
    let fx = Fx::new(Some(runner.clone()), None).await;
    let engine_on = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let gate = engine_on.clone();
    fx.service
        .set_ai_gate(Arc::new(move || gate.load(Ordering::SeqCst)));
    let now = Timestamp::now();
    let mut spec = TaskSpec::new(
        "엔진 꺼짐 동안",
        "agent_goal",
        TaskTrigger {
            run_at: Some(now.plus_seconds(0.1)),
            ..TaskTrigger::default()
        },
    );
    spec.arguments = json!({"goal": "요약"}).as_object().unwrap().clone();
    let agent = fx.service.schedule(spec, "ui").await.unwrap();
    let reminder = fx
        .service
        .schedule(reminder_spec("알림", now.plus_seconds(0.1)), "ui")
        .await
        .unwrap();
    fx.service.start().await.unwrap();
    fx.service.kick();
    // The reminder runs; the agent run waits (neither started nor failed) while the engine is off.
    fx.wait_run(reminder.id, TaskRunStatus::Succeeded).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(fx.service.ai_paused());
    assert!(runner.started.lock().unwrap().is_empty());
    assert!(fx
        .store
        .list_runs(Some(agent.id), 10)
        .await
        .unwrap()
        .is_empty());
    // On again: it runs once.
    engine_on.store(true, Ordering::SeqCst);
    fx.service.set_ai_paused(false);
    fx.wait_run(agent.id, TaskRunStatus::Succeeded).await;
    assert_eq!(runner.started.lock().unwrap().len(), 1);
    fx.service.stop().await.unwrap();
}
