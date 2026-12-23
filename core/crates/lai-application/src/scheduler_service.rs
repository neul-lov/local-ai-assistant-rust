//! Task Scheduler service (Phase 7): persistent one-shot and recurring tasks.
//!
//! * **Slot claims, never duplicates.** Every due task claims `(task_id, scheduled_for)` through
//!   [`SchedulerStore::claim_slot`] inside a `BEGIN IMMEDIATE` transaction with
//!   `UNIQUE(task_id, scheduled_for)`. A restart, a sleep/wake cycle or a racing caller cannot run
//!   the same slot twice; a retry reuses the same run row and raises `attempt`.
//! * **Kinds.** `agent_goal` (an agent task, resumed after a crash when it was interrupted),
//!   `backup` (a verified SQLite backup) and `reminder` (a notification). Arguments are validated
//!   against each kind's strict model when the task is created or updated.
//! * **Settings.** `scheduler.enabled` (off = nothing runs, state kept),
//!   `scheduler.max_concurrent_tasks` (running at once) and `scheduler.run_on_battery` (off: a
//!   recurring task records the slot `skipped` with reason `battery` and moves on; a one-shot task
//!   waits until its `expires_at`).
//! * **Lifecycle.** Expiry cancels a task; failures retry per `RetryPolicy` with backoff; final
//!   failure notifies the app (`NotificationService`, honouring `ui.show_notifications`) and is
//!   audited (`scheduler.run`, `scheduler.failed`, `scheduler.cancel`).
//! * **Sleep/wake.** `system.power(sleep)` suspends new work; `wake` kicks the loop, which runs
//!   at most one missed slot per task (no catch-up storm) and never repeats a claimed slot.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use log::warn;
use tokio::sync::{watch, Notify};
use tokio::task::JoinHandle;
use uuid::Uuid;

use lai_contracts::audit::{AuditEvent, AuditOutcome, AuditSink};
use lai_contracts::base::Timestamp;
use lai_contracts::components::native_ui::{
    NewUINotification, NotificationLevel, UINotificationKind,
};
use lai_contracts::components::scheduler::{
    parse_task_arguments, AgentGoalArgs, ScheduledTask, SchedulerStore, TaskKindArgs, TaskRun,
    TaskRunStatus, TaskSpec, TaskStatus, TaskUpdate, TASK_KINDS,
};
use lai_contracts::errors::{ErrorCode, LaiError, LaiResult};
use lai_contracts::lifecycle::{Component, HealthCheck};
use lai_contracts::storage::BackupService;
use lai_contracts::tasks::{TaskKind, TaskTracker};
use lai_contracts::{json_map, JsonValue};

use crate::cron::{next_after_slot, next_occurrence};
use crate::notifications::{display, NotificationService};
use crate::screen_service::{Clock, SettingSource};
use crate::tasks::{CancelCallback, TaskRegistry, TrackOptions};
use crate::util::{truncate_chars, truthy};

pub const ENABLED_KEY: &str = "scheduler.enabled";
pub const MAX_CONCURRENT_KEY: &str = "scheduler.max_concurrent_tasks";
pub const RUN_ON_BATTERY_KEY: &str = "scheduler.run_on_battery";
/// Longest the loop sleeps without re-reading settings/tasks (the roadmap's 60 s recompute).
const MAX_IDLE_TICK: Duration = Duration::from_secs(60);
const ACTOR: &str = "scheduler";

// --------------------------------------------------------------------------- agent runner

/// A request from an `agent_goal` scheduled run.
#[derive(Clone, Debug)]
pub struct AgentGoalRequest {
    /// The scheduled run row (`scheduled_task_runs.id`); persisted on the agent task so a
    /// restart can find and resume it even if the id never reached the run row.
    pub scheduler_run_id: Uuid,
    pub goal: String,
    pub session_id: Option<Uuid>,
    pub allowed_tools: Option<Vec<String>>,
    pub max_steps: Option<i64>,
    pub actor: String,
}

/// The agent task an `agent_goal` run ended with.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentGoalOutcome {
    pub agent_task_id: Uuid,
    /// Final `AgentTaskStatus` wire value.
    pub status: String,
    pub answer: Option<String>,
    pub error: Option<String>,
    pub error_code: Option<String>,
}

/// Persists the started agent task id on the run row (so a restart can resume it). The error is
/// reported back to the runner, which logs it explicitly; the authoritative link lives on the
/// agent task row (`scheduler_run_id`) either way.
pub type AgentStartedHook = Arc<dyn Fn(Uuid) -> BoxFuture<'static, LaiResult<()>> + Send + Sync>;

/// Runs and resumes agent tasks for the scheduler. Implemented in `lai-agent` over
/// `AgentService`; kept as a trait so the scheduler service only depends on contracts.
#[async_trait]
pub trait AgentGoalRunner: Send + Sync {
    async fn run_goal(
        &self,
        request: AgentGoalRequest,
        on_started: AgentStartedHook,
    ) -> LaiResult<AgentGoalOutcome>;
    async fn resume_goal(&self, agent_task_id: Uuid, actor: &str) -> LaiResult<AgentGoalOutcome>;
    /// The agent task already created for this scheduled run (`scheduler_run_id`), if any.
    async fn agent_task_for_run(&self, scheduler_run_id: Uuid) -> LaiResult<Option<Uuid>>;
    /// Cancel the agent task of this scheduled run (the user cancelled the scheduled run, or it
    /// went over `max_runtime_seconds`). Waiting on a goal never cancels it by itself: when the
    /// core stops, the agent task is left to be interrupted and resumed on the next start.
    async fn cancel_goal(&self, scheduler_run_id: Uuid, actor: &str) -> LaiResult<()>;
}

// --------------------------------------------------------------------------- dependencies

pub struct SchedulerDeps {
    pub store: Arc<dyn SchedulerStore>,
    pub settings: SettingSource,
    /// Whether the Mac is on battery power now (config/hardware).
    pub on_battery: Arc<dyn Fn() -> bool + Send + Sync>,
    pub backup: Option<Arc<dyn BackupService>>,
    pub notifications: Option<Arc<NotificationService>>,
    pub agent_runner: Option<Arc<dyn AgentGoalRunner>>,
    pub audit: Arc<dyn AuditSink>,
    pub tasks: TaskRegistry,
}

struct RunningRun {
    cancel: watch::Sender<bool>,
    handle: JoinHandle<()>,
}

struct Inner {
    store: Arc<dyn SchedulerStore>,
    settings: SettingSource,
    on_battery: Arc<dyn Fn() -> bool + Send + Sync>,
    backup: Option<Arc<dyn BackupService>>,
    notifications: Option<Arc<NotificationService>>,
    agent_runner: Option<Arc<dyn AgentGoalRunner>>,
    audit: Arc<dyn AuditSink>,
    tasks: TaskRegistry,
    clock: Clock,
    running: Mutex<HashMap<Uuid, RunningRun>>,
    wake: Notify,
    loop_task: Mutex<Option<JoinHandle<()>>>,
    recovered: AtomicBool,
    suspended: AtomicBool,
    /// The AI engine is off: `agent_goal` runs wait (they are neither started nor failed).
    ai_paused: AtomicBool,
    /// Reads `engine.enabled` (false: paused) — the persisted state, valid before any listener fires.
    ai_gate: Mutex<Option<Arc<dyn Fn() -> bool + Send + Sync>>>,
}

/// The Task Scheduler service. Cheap to clone (shared state).
#[derive(Clone)]
pub struct SchedulerService {
    inner: Arc<Inner>,
}

enum RunOutcome {
    Succeeded(JsonValue),
    Failed(String),
    Cancelled,
}

fn not_found(task_id: Uuid) -> LaiError {
    LaiError::not_found("no such scheduled task").detail("task_id", task_id.to_string())
}

fn error_text(err: &LaiError) -> String {
    truncate_chars(&format!("{}: {}", err.code, err.message), 2000)
}

impl SchedulerService {
    pub fn new(deps: SchedulerDeps) -> Self {
        Self {
            inner: Arc::new(Inner {
                store: deps.store,
                settings: deps.settings,
                on_battery: deps.on_battery,
                backup: deps.backup,
                notifications: deps.notifications,
                agent_runner: deps.agent_runner,
                audit: deps.audit,
                tasks: deps.tasks,
                clock: Arc::new(Timestamp::now),
                running: Mutex::new(HashMap::new()),
                wake: Notify::new(),
                loop_task: Mutex::new(None),
                recovered: AtomicBool::new(false),
                suspended: AtomicBool::new(false),
                ai_paused: AtomicBool::new(false),
                ai_gate: Mutex::new(None),
            }),
        }
    }

    fn now(&self) -> Timestamp {
        (self.inner.clock)()
    }

    fn enabled(&self) -> bool {
        truthy(&(self.inner.settings)(ENABLED_KEY))
    }

    fn max_concurrent(&self) -> usize {
        (self.inner.settings)(MAX_CONCURRENT_KEY)
            .as_i64()
            .unwrap_or(1)
            .clamp(1, 4) as usize
    }

    fn run_on_battery(&self) -> bool {
        truthy(&(self.inner.settings)(RUN_ON_BATTERY_KEY))
    }

    fn running_count(&self) -> usize {
        self.inner
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    fn is_running(&self, task_id: Uuid) -> bool {
        self.inner
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&task_id)
    }

    /// Wake the loop (settings changed, wake from sleep, a run finished).
    pub fn kick(&self) {
        self.inner.wake.notify_one();
    }

    pub fn settings_changed(&self, keys: &[String]) {
        if keys.iter().any(|k| k.starts_with("scheduler.")) {
            self.kick();
        }
    }

    // ------------------------------------------------------------------ power gate

    pub fn on_sleep(&self) {
        self.inner.suspended.store(true, Ordering::SeqCst);
    }

    pub fn on_wake(&self) {
        self.inner.suspended.store(false, Ordering::SeqCst);
        self.kick();
    }

    pub fn suspended(&self) -> bool {
        self.inner.suspended.load(Ordering::SeqCst)
    }

    /// The AI engine was turned off (true) or on (false): due `agent_goal` runs wait while it is
    /// off and start once it is on again. Other kinds (backup, reminder) keep running.
    pub fn set_ai_paused(&self, paused: bool) {
        self.inner.ai_paused.store(paused, Ordering::SeqCst);
        if !paused {
            self.kick();
        }
    }

    pub fn ai_paused(&self) -> bool {
        let gate = self
            .inner
            .ai_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.inner.ai_paused.load(Ordering::SeqCst) || gate.is_some_and(|enabled| !enabled())
    }

    /// `enabled` answers whether the AI engine is on (the `engine.enabled` setting).
    pub fn set_ai_gate(&self, enabled: Arc<dyn Fn() -> bool + Send + Sync>) {
        *self.inner.ai_gate.lock().unwrap_or_else(|e| e.into_inner()) = Some(enabled);
    }

    fn waits_for_ai(&self, task: &ScheduledTask) -> bool {
        task.spec.kind == "agent_goal" && self.ai_paused()
    }

    // ------------------------------------------------------------------ IPC operations

    /// Create a task (`scheduler.create`). User-created tasks from the app need no approval.
    pub async fn schedule(&self, spec: TaskSpec, actor: &str) -> LaiResult<ScheduledTask> {
        spec.validate()?;
        parse_task_arguments(&spec.kind, &spec.arguments)?;
        let now = self.now();
        if let Some(run_at) = spec.trigger.run_at {
            if run_at <= now {
                return Err(LaiError::validation("run_at must be in the future")
                    .detail("run_at", run_at.to_wire()));
            }
        }
        let next = next_occurrence(&spec.trigger, now).ok_or_else(|| {
            LaiError::validation("the trigger has no upcoming occurrence")
                .detail("timezone", spec.trigger.timezone.clone())
        })?;
        let paused = !spec.enabled;
        let status = if paused {
            TaskStatus::Paused
        } else {
            TaskStatus::Scheduled
        };
        let task = ScheduledTask {
            id: Uuid::new_v4(),
            spec: spec.clone(),
            status,
            paused,
            next_run_at: Some(next),
            last_run_at: None,
            attempts: 0,
            last_error: None,
            run_count: 0,
            created_at: now,
            updated_at: now,
        };
        let created = self.inner.store.create_task(task).await?;
        self.audit(
            "scheduler.create",
            actor,
            AuditOutcome::Success,
            json_map! {
                "task_id" => created.id.to_string(),
                "name" => created.spec.name.clone(),
                "kind" => created.spec.kind.clone(),
                "next_run_at" => created.next_run_at.map(|t| t.to_wire()),
            },
        )
        .await;
        self.kick();
        Ok(created)
    }

    /// Update a task (`scheduler.update`): rename, trigger, arguments, priority, pause/resume,
    /// expiry, retry policy or runtime limit.
    pub async fn update(&self, update: TaskUpdate, actor: &str) -> LaiResult<ScheduledTask> {
        update.validate_basic()?;
        let requested_paused = update.requested_paused();
        let mut task = self
            .inner
            .store
            .get_task(update.task_id)
            .await?
            .ok_or_else(|| not_found(update.task_id))?;
        if task.status == TaskStatus::Cancelled {
            return Err(LaiError::conflict("the scheduled task is cancelled")
                .detail("task_id", task.id.to_string()));
        }
        let now = self.now();
        let mut trigger_changed = false;
        if let Some(name) = update.name {
            task.spec.name = name;
        }
        if let Some(trigger) = update.trigger {
            task.spec.trigger = trigger;
            trigger_changed = true;
        }
        if let Some(arguments) = update.arguments {
            parse_task_arguments(&task.spec.kind, &arguments)?;
            task.spec.arguments = arguments;
        }
        if let Some(priority) = update.priority {
            task.spec.priority = priority;
        }
        if update.clear_expires_at {
            task.spec.expires_at = None;
        } else if let Some(expires_at) = update.expires_at {
            task.spec.expires_at = expires_at;
        }
        if let Some(retry) = update.retry {
            task.spec.retry = retry;
        }
        if let Some(max_runtime) = update.max_runtime_seconds {
            task.spec.max_runtime_seconds = max_runtime;
        }
        let running = self.is_running(task.id);
        if let Some(paused) = requested_paused {
            task.paused = paused;
            task.spec.enabled = !paused;
            if !running {
                if paused {
                    task.status = TaskStatus::Paused;
                } else {
                    task.status = TaskStatus::Scheduled;
                    let needs_next = match task.next_run_at {
                        None => true,
                        Some(next) => next <= now,
                    };
                    if needs_next || trigger_changed {
                        if let Some(run_at) = task.spec.trigger.run_at {
                            if run_at <= now {
                                return Err(LaiError::validation("run_at must be in the future")
                                    .detail("run_at", run_at.to_wire()));
                            }
                        }
                        task.next_run_at = next_occurrence(&task.spec.trigger, now);
                        if task.next_run_at.is_none() {
                            return Err(LaiError::validation(
                                "the trigger has no upcoming occurrence",
                            ));
                        }
                    }
                }
            }
        }
        if trigger_changed && !task.paused && !running {
            if let Some(run_at) = task.spec.trigger.run_at {
                if run_at <= now {
                    return Err(LaiError::validation("run_at must be in the future")
                        .detail("run_at", run_at.to_wire()));
                }
            }
            task.next_run_at = next_occurrence(&task.spec.trigger, now);
            if task.next_run_at.is_none() {
                return Err(LaiError::validation(
                    "the trigger has no upcoming occurrence",
                ));
            }
            if task.status == TaskStatus::Interrupted {
                task.status = TaskStatus::Scheduled;
            }
        }
        if !task.paused && task.status == TaskStatus::Paused {
            task.status = TaskStatus::Scheduled;
        }
        task.updated_at = now;
        self.inner.store.update_task(task.clone()).await?;
        self.audit(
            "scheduler.update",
            actor,
            AuditOutcome::Success,
            json_map! {
                "task_id" => task.id.to_string(),
                "paused" => task.paused,
                "next_run_at" => task.next_run_at.map(|t| t.to_wire()),
            },
        )
        .await;
        self.kick();
        Ok(task)
    }

    /// Cancel a task (`scheduler.cancel`): it never runs again; a run in progress is cancelled.
    pub async fn cancel(&self, task_id: Uuid, actor: &str) -> LaiResult<ScheduledTask> {
        let task = self
            .inner
            .store
            .get_task(task_id)
            .await?
            .ok_or_else(|| not_found(task_id))?;
        if task.status == TaskStatus::Cancelled {
            return Ok(task);
        }
        let now = self.now();
        let mut cancelled = task.clone();
        cancelled.status = TaskStatus::Cancelled;
        cancelled.paused = false;
        cancelled.spec.enabled = false;
        cancelled.next_run_at = None;
        cancelled.updated_at = now;
        self.inner.store.update_task(cancelled.clone()).await?;
        // Cancel an execution in progress; it records its interrupted run itself.
        let sender = self
            .inner
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&task_id)
            .map(|r| r.cancel.clone());
        if let Some(sender) = sender {
            sender.send_replace(true);
            for _ in 0..100 {
                if !self.is_running(task_id) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        let final_task = self
            .inner
            .store
            .get_task(task_id)
            .await?
            .unwrap_or(cancelled);
        self.audit(
            "scheduler.cancel",
            actor,
            AuditOutcome::Success,
            json_map! {
                "task_id" => task_id.to_string(),
                "name" => final_task.spec.name.clone(),
            },
        )
        .await;
        self.kick();
        Ok(final_task)
    }

    pub async fn list_tasks(&self) -> LaiResult<Vec<ScheduledTask>> {
        self.inner.store.list_tasks().await
    }

    pub async fn runs(&self, task_id: Option<Uuid>, limit: i64) -> LaiResult<Vec<TaskRun>> {
        self.inner
            .store
            .list_runs(task_id, limit.clamp(1, 200))
            .await
    }

    // ------------------------------------------------------------------ recovery

    /// Startup recovery: every `running` run a crash left becomes `interrupted`. A retryable one
    /// is scheduled again on the same slot row after its backoff (an `agent_goal` resumes its
    /// agent task); one without attempts left is failed and its task finalized.
    pub async fn recover(&self) -> LaiResult<()> {
        self.inner.recovered.store(true, Ordering::SeqCst);
        let now = self.now();
        let interrupted = self.inner.store.recover_running(now).await?;
        let count = interrupted.len();
        for run in interrupted {
            let Some(task) = self.inner.store.get_task(run.task_id).await? else {
                continue;
            };
            if task.status == TaskStatus::Cancelled {
                self.inner
                    .store
                    .finish_run(
                        run.id,
                        TaskRunStatus::Cancelled,
                        now,
                        Some("cancelled".into()),
                        JsonValue::Null,
                    )
                    .await?;
                continue;
            }
            if task.paused || !task.spec.enabled {
                // Stays interrupted; resuming the task retries the slot.
                continue;
            }
            if run.attempt < task.spec.retry.max_attempts {
                let mut updated = task.clone();
                updated.status = TaskStatus::Scheduled;
                updated.attempts = run.attempt;
                updated.next_run_at =
                    Some(now.plus_seconds(task.spec.retry.backoff_seconds as f64));
                updated.last_error = Some("interrupted: the core restarted".into());
                updated.updated_at = now;
                let next_wire = updated.next_run_at.map(|t| t.to_wire());
                self.inner.store.update_task(updated).await?;
                self.audit(
                    "scheduler.recover",
                    ACTOR,
                    AuditOutcome::Success,
                    json_map! {
                        "task_id" => task.id.to_string(),
                        "run_id" => run.id.to_string(),
                        "action" => "retry",
                        "next_run_at" => next_wire,
                    },
                )
                .await;
            } else {
                let error = "interrupted: the core restarted and no attempts are left".to_string();
                self.inner
                    .store
                    .finish_run(
                        run.id,
                        TaskRunStatus::Failed,
                        now,
                        Some(error.clone()),
                        JsonValue::Null,
                    )
                    .await?;
                self.finalize_failure(&task, &run, error, now).await?;
            }
        }
        if count > 0 {
            self.audit(
                "scheduler.recover",
                ACTOR,
                AuditOutcome::Success,
                json_map! {"interrupted" => count},
            )
            .await;
        }
        Ok(())
    }

    // ------------------------------------------------------------------ the loop

    async fn run_loop(self: Arc<Self>) {
        // Give the composition root a moment to finish `agent.recover()` and call `kick()`.
        let _ = tokio::time::timeout(Duration::from_millis(500), self.inner.wake.notified()).await;
        loop {
            self.tick().await;
            let wait = self.next_wait().await;
            tokio::select! {
                _ = self.inner.wake.notified() => {}
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }

    async fn tick(self: &Arc<Self>) {
        if self.suspended() {
            return;
        }
        // Recovery resumes interrupted agent runs, so it waits for the AI engine too.
        if !self.inner.recovered.load(Ordering::SeqCst) && !self.ai_paused() {
            if let Err(err) = self.recover().await {
                warn!(target: "lai_core.application.scheduler", "scheduler recovery failed: {}", err.message);
            }
        }
        if !self.enabled() || self.suspended() {
            return;
        }
        let mut tasks = match self.inner.store.list_tasks().await {
            Ok(t) => t,
            Err(err) => {
                warn!(target: "lai_core.application.scheduler", "could not list tasks: {}", err.message);
                return;
            }
        };
        // Higher priority first, then the earliest slot.
        tasks.sort_by(|a, b| {
            b.spec
                .priority
                .cmp(&a.spec.priority)
                .then_with(|| a.next_run_at.cmp(&b.next_run_at))
                .then_with(|| a.created_at.cmp(&b.created_at))
        });
        let battery = (self.inner.on_battery)();
        let run_on_battery = self.run_on_battery();
        let max_concurrent = self.max_concurrent();
        for task in tasks {
            if self.suspended() || !self.enabled() {
                return;
            }
            let now = self.now();
            // Expiry: cancel instead of running.
            if let Some(expires_at) = task.spec.expires_at {
                let terminal = matches!(
                    task.status,
                    TaskStatus::Cancelled | TaskStatus::Succeeded | TaskStatus::Failed
                );
                if now >= expires_at && !terminal && !self.is_running(task.id) {
                    self.expire(&task, now).await;
                    continue;
                }
            }
            if task.paused
                || !task.spec.enabled
                || matches!(
                    task.status,
                    TaskStatus::Paused | TaskStatus::Cancelled | TaskStatus::Running
                )
            {
                continue;
            }
            let Some(slot) = task.next_run_at else {
                continue;
            };
            if slot > now || self.is_running(task.id) || self.waits_for_ai(&task) {
                continue;
            }
            if battery && !run_on_battery {
                if task.spec.trigger.is_recurring() {
                    self.skip_for_battery(&task, slot, now).await;
                }
                // One-shot tasks wait on battery until expires_at or the power source changes.
                continue;
            }
            if self.running_count() >= max_concurrent {
                continue;
            }
            self.start_due(task, slot, now).await;
        }
    }

    async fn next_wait(&self) -> Duration {
        if self.suspended() || !self.enabled() {
            return MAX_IDLE_TICK;
        }
        let tasks = match self.inner.store.list_tasks().await {
            Ok(t) => t,
            Err(_) => return MAX_IDLE_TICK,
        };
        let now = self.now();
        let battery = (self.inner.on_battery)();
        let run_on_battery = self.run_on_battery();
        let full = self.running_count() >= self.max_concurrent();
        let mut earliest: Option<f64> = None;
        for task in tasks {
            if task.paused
                || !task.spec.enabled
                || matches!(
                    task.status,
                    TaskStatus::Paused | TaskStatus::Cancelled | TaskStatus::Running
                )
            {
                continue;
            }
            let terminal = matches!(
                task.status,
                TaskStatus::Cancelled | TaskStatus::Succeeded | TaskStatus::Failed
            );
            if !terminal {
                if let Some(expires_at) = task.spec.expires_at {
                    if expires_at <= now {
                        return Duration::ZERO;
                    }
                    let wait = expires_at.seconds_since(&now).max(0.0);
                    earliest = Some(earliest.map_or(wait, |e: f64| e.min(wait)));
                }
            }
            let Some(slot) = task.next_run_at else {
                continue;
            };
            if self.waits_for_ai(&task) {
                // turning the engine on wakes the loop
                continue;
            }
            if slot <= now {
                if battery && !run_on_battery && !task.spec.trigger.is_recurring() {
                    // deferred one-shot: re-check the power source periodically
                    continue;
                }
                if full {
                    // wait for a running task to finish (it wakes the loop)
                    continue;
                }
                return Duration::ZERO;
            }
            let wait = slot.seconds_since(&now).max(0.0);
            earliest = Some(earliest.map_or(wait, |e: f64| e.min(wait)));
        }
        match earliest {
            Some(seconds) => Duration::from_secs_f64(seconds).min(MAX_IDLE_TICK),
            None => MAX_IDLE_TICK,
        }
    }

    async fn expire(&self, task: &ScheduledTask, now: Timestamp) {
        let mut updated = task.clone();
        updated.status = TaskStatus::Cancelled;
        updated.paused = false;
        updated.spec.enabled = false;
        updated.next_run_at = None;
        updated.last_error = Some("expired".into());
        updated.updated_at = now;
        if let Err(err) = self.inner.store.update_task(updated).await {
            warn!(target: "lai_core.application.scheduler", "could not expire task: {}", err.message);
            return;
        }
        self.audit(
            "scheduler.cancel",
            ACTOR,
            AuditOutcome::Success,
            json_map! {
                "task_id" => task.id.to_string(),
                "name" => task.spec.name.clone(),
                "reason" => "expired",
            },
        )
        .await;
    }

    async fn skip_for_battery(&self, task: &ScheduledTask, slot: Timestamp, now: Timestamp) {
        let inserted = match self
            .inner
            .store
            .record_skipped(task.id, slot, "battery", now)
            .await
        {
            Ok(inserted) => inserted,
            Err(err) => {
                warn!(target: "lai_core.application.scheduler", "could not record skipped run: {}", err.message);
                return;
            }
        };
        let mut updated = task.clone();
        updated.next_run_at = next_after_slot(&task.spec.trigger, slot, now);
        updated.status = TaskStatus::Scheduled;
        updated.updated_at = now;
        if updated.next_run_at.is_none() {
            updated.status = TaskStatus::Cancelled;
        }
        let _ = self.inner.store.update_task(updated).await;
        if inserted {
            self.audit(
                "scheduler.run",
                ACTOR,
                AuditOutcome::Denied,
                json_map! {
                    "task_id" => task.id.to_string(),
                    "kind" => task.spec.kind.clone(),
                    "scheduled_for" => slot.to_wire(),
                    "status" => "skipped",
                    "reason" => "battery",
                },
            )
            .await;
        }
    }

    async fn start_due(self: &Arc<Self>, task: ScheduledTask, slot: Timestamp, now: Timestamp) {
        let max_attempts = task.spec.retry.max_attempts;
        let claimed = match self
            .inner
            .store
            .claim_slot(task.id, slot, max_attempts, now)
            .await
        {
            Ok(run) => run,
            Err(err) => {
                warn!(target: "lai_core.application.scheduler", "could not claim slot: {}", err.message);
                return;
            }
        };
        let Some(run) = claimed else {
            // The slot already has a finished (or running) row, or the task was paused/cancelled
            // after we listed it. Advance a recurring task past this slot so the loop never spins.
            self.settle_unclaimable(&task, slot, now).await;
            return;
        };
        let mut running = self.inner.running.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, rx) = watch::channel(false);
        // The dashboard cancellation callback sends on the same signal as `scheduler.cancel`.
        let dashboard_cancel = tx.clone();
        let me = self.clone();
        let task_for_run = task.clone();
        let handle = tokio::spawn(async move {
            me.execute_run(task_for_run, run, rx, dashboard_cancel)
                .await;
        });
        // Insert while still holding the lock: the spawned run removes itself under the same
        // lock when it finishes, so a run that finishes immediately cannot leave a stale entry.
        running.insert(task.id, RunningRun { cancel: tx, handle });
        drop(running);
        self.kick();
    }

    async fn settle_unclaimable(&self, task: &ScheduledTask, slot: Timestamp, now: Timestamp) {
        let latest = match self.inner.store.get_task(task.id).await {
            Ok(Some(t)) => t,
            _ => return,
        };
        if latest.status == TaskStatus::Cancelled
            || latest.paused
            || !latest.spec.enabled
            || self.is_running(latest.id)
        {
            return;
        }
        let existing = self
            .inner
            .store
            .run_for_slot(latest.id, slot)
            .await
            .ok()
            .flatten();
        let mut updated = latest.clone();
        if latest.spec.trigger.is_recurring() {
            updated.next_run_at = next_after_slot(&latest.spec.trigger, slot, now);
            if updated.next_run_at.is_none() {
                updated.status = TaskStatus::Cancelled;
            } else {
                updated.status = TaskStatus::Scheduled;
            }
        } else {
            updated.next_run_at = None;
            updated.status = match existing.as_ref().map(|r| r.status) {
                Some(TaskRunStatus::Succeeded) => TaskStatus::Succeeded,
                Some(TaskRunStatus::Cancelled) => TaskStatus::Cancelled,
                Some(TaskRunStatus::Failed) => TaskStatus::Failed,
                _ => TaskStatus::Cancelled,
            };
        }
        updated.updated_at = now;
        let _ = self.inner.store.update_task(updated).await;
    }

    // ------------------------------------------------------------------ one run

    async fn execute_run(
        self: Arc<Self>,
        task: ScheduledTask,
        run: TaskRun,
        cancel_rx: watch::Receiver<bool>,
        cancel_tx: watch::Sender<bool>,
    ) {
        let mut cancel_rx = cancel_rx;
        let cancel: CancelCallback = Arc::new(move || {
            let cancel_tx = cancel_tx.clone();
            Box::pin(async move {
                cancel_tx.send_replace(true);
            })
        });
        let guard = self.inner.tasks.track(
            TaskKind::ScheduledTask,
            &format!("Scheduled task: {}", task.spec.name),
            TrackOptions::new(None, Some(ACTOR)).cancel(cancel),
        );
        let max_runtime = Duration::from_secs(task.spec.max_runtime_seconds.max(1) as u64);
        // Set when the run ends early on purpose (cancelled, or over its runtime limit): then an
        // `agent_goal` run's agent task is cancelled too. A core stop aborts this future instead
        // and leaves the agent task to be interrupted and resumed.
        let mut stopped_early = false;
        let outcome = {
            let run_future = self.run_kind(&task, &run);
            tokio::pin!(run_future);
            let wait_cancel = async {
                let _ = cancel_rx.wait_for(|cancelled| *cancelled).await;
            };
            tokio::select! {
                biased;
                _ = wait_cancel => {
                    stopped_early = true;
                    RunOutcome::Cancelled
                }
                result = tokio::time::timeout(max_runtime, &mut run_future) => match result {
                    Err(_) => {
                        stopped_early = true;
                        RunOutcome::Failed(format!(
                            "the task exceeded its max_runtime_seconds ({})",
                            task.spec.max_runtime_seconds
                        ))
                    }
                    Ok(Ok(outcome)) => outcome,
                    Ok(Err(err)) => {
                        if err.code == ErrorCode::Cancelled {
                            RunOutcome::Cancelled
                        } else {
                            RunOutcome::Failed(error_text(&err))
                        }
                    }
                },
            }
        };
        if stopped_early && task.spec.kind == "agent_goal" {
            if let Some(runner) = &self.inner.agent_runner {
                if let Err(err) = runner.cancel_goal(run.id, ACTOR).await {
                    warn!(
                        target: "lai_core.application.scheduler",
                        "could not cancel the agent task of run {}: {}", run.id, err.message
                    );
                }
            }
        }
        drop(guard);
        let finished = self.now();
        let task_id = task.id;
        let result = self.finish_run_record(task, run, outcome, finished).await;
        if let Err(err) = result {
            warn!(target: "lai_core.application.scheduler", "could not record scheduled run: {}", err.message);
        }
        // Remove from the running map *after* the DB reflects the result.
        self.inner
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&task_id);
        self.kick();
    }

    async fn run_kind(&self, task: &ScheduledTask, run: &TaskRun) -> LaiResult<RunOutcome> {
        let kind_args = parse_task_arguments(&task.spec.kind, &task.spec.arguments)?;
        match kind_args {
            TaskKindArgs::AgentGoal(args) => self.run_agent_goal(task, run, args).await,
            TaskKindArgs::Backup(_) => match &self.inner.backup {
                Some(backup) => match backup.create_backup().await {
                    Ok(info) => Ok(RunOutcome::Succeeded(serde_json::json!({
                        "path": info.path.display().to_string(),
                        "size_bytes": info.size_bytes,
                    }))),
                    Err(err) => Ok(RunOutcome::Failed(error_text(&err))),
                },
                None => Ok(RunOutcome::Failed(
                    "no backup service is available".to_string(),
                )),
            },
            TaskKindArgs::Reminder(args) => {
                let title = truncate_chars(&args.title, 256);
                let body = truncate_chars(&args.body, 4096);
                let mut notified = false;
                if let Some(notifications) = &self.inner.notifications {
                    let note = NewUINotification::new(
                        UINotificationKind::System,
                        truncate_chars(&display(&title), 256),
                        truncate_chars(&display(&body), 4096),
                    );
                    match notifications.publish(note).await {
                        Ok(_) => notified = true,
                        Err(err) => return Ok(RunOutcome::Failed(error_text(&err))),
                    }
                }
                Ok(RunOutcome::Succeeded(serde_json::json!({
                    "notified": notified,
                    "title": title,
                })))
            }
        }
    }

    async fn run_agent_goal(
        &self,
        task: &ScheduledTask,
        run: &TaskRun,
        args: AgentGoalArgs,
    ) -> LaiResult<RunOutcome> {
        let Some(runner) = self.inner.agent_runner.clone() else {
            return Ok(RunOutcome::Failed(
                "no agent runner is available".to_string(),
            ));
        };
        let outcome = match run.agent_task_id {
            Some(agent_task_id) => runner.resume_goal(agent_task_id, ACTOR).await,
            None => {
                // No agent task id on the run row: either this is a fresh run, or the core died
                // after creating the agent task (which stores `scheduler_run_id` in the same
                // INSERT) but before writing its id back to the run row. Look for an existing
                // task first so recovery resumes it instead of spawning a duplicate.
                match runner.agent_task_for_run(run.id).await {
                    Ok(Some(agent_task_id)) => {
                        if let Err(err) = self
                            .inner
                            .store
                            .set_run_agent_task(run.id, agent_task_id)
                            .await
                        {
                            warn!(
                                target: "lai_core.application.scheduler",
                                "could not link recovered agent task {} to run {}: {}",
                                agent_task_id, run.id, err.message
                            );
                        }
                        runner.resume_goal(agent_task_id, ACTOR).await
                    }
                    Ok(None) => {
                        let store = self.inner.store.clone();
                        let run_id = run.id;
                        let on_started: AgentStartedHook = Arc::new(move |agent_task_id| {
                            let store = store.clone();
                            Box::pin(async move {
                                store.set_run_agent_task(run_id, agent_task_id).await
                            })
                        });
                        let request = AgentGoalRequest {
                            scheduler_run_id: run.id,
                            goal: args.goal.clone(),
                            session_id: args.session_id,
                            allowed_tools: args.allowed_tools.clone(),
                            max_steps: args.max_steps,
                            actor: ACTOR.to_string(),
                        };
                        runner.run_goal(request, on_started).await
                    }
                    Err(err) => Err(err),
                }
            }
        };
        let _ = task;
        match outcome {
            Ok(outcome) => {
                if outcome.status == "succeeded" {
                    Ok(RunOutcome::Succeeded(serde_json::json!({
                        "agent_task_id": outcome.agent_task_id.to_string(),
                        "answer": outcome.answer,
                    })))
                } else if outcome.status == "cancelled" {
                    Ok(RunOutcome::Cancelled)
                } else {
                    let message = outcome
                        .error
                        .clone()
                        .unwrap_or_else(|| format!("the agent task ended {}", outcome.status));
                    let message = match &outcome.error_code {
                        Some(code) if !code.is_empty() => format!("{code}: {message}"),
                        _ => message,
                    };
                    Ok(RunOutcome::Failed(truncate_chars(&message, 2000)))
                }
            }
            Err(err) => {
                if err.code == ErrorCode::Cancelled {
                    Ok(RunOutcome::Cancelled)
                } else {
                    Ok(RunOutcome::Failed(error_text(&err)))
                }
            }
        }
    }

    async fn finish_run_record(
        &self,
        task: ScheduledTask,
        run: TaskRun,
        outcome: RunOutcome,
        finished: Timestamp,
    ) -> LaiResult<()> {
        let latest = self
            .inner
            .store
            .get_task(task.id)
            .await?
            .unwrap_or_else(|| task.clone());
        let externally_cancelled = latest.status == TaskStatus::Cancelled;
        match outcome {
            RunOutcome::Succeeded(value) => {
                self.inner
                    .store
                    .finish_run(
                        run.id,
                        TaskRunStatus::Succeeded,
                        finished,
                        None,
                        value.clone(),
                    )
                    .await?;
                let mut updated = latest.clone();
                updated.run_count += 1;
                updated.last_run_at = Some(finished);
                updated.attempts = run.attempt;
                updated.last_error = None;
                updated.updated_at = finished;
                if externally_cancelled {
                    updated.status = TaskStatus::Cancelled;
                    updated.next_run_at = None;
                    updated.paused = false;
                    updated.spec.enabled = false;
                } else if updated.spec.trigger.is_recurring() {
                    updated.next_run_at =
                        next_after_slot(&updated.spec.trigger, run.scheduled_for, finished);
                    if updated.next_run_at.is_none() {
                        updated.status = TaskStatus::Cancelled;
                    } else if updated.paused || !updated.spec.enabled {
                        updated.status = TaskStatus::Paused;
                    } else {
                        updated.status = TaskStatus::Scheduled;
                    }
                } else {
                    updated.status = TaskStatus::Succeeded;
                    updated.next_run_at = None;
                }
                self.inner.store.update_task(updated).await?;
                self.audit(
                    "scheduler.run",
                    ACTOR,
                    AuditOutcome::Success,
                    json_map! {
                        "task_id" => task.id.to_string(),
                        "run_id" => run.id.to_string(),
                        "kind" => task.spec.kind.clone(),
                        "scheduled_for" => run.scheduled_for.to_wire(),
                        "attempt" => run.attempt,
                        "status" => "succeeded",
                    },
                )
                .await;
            }
            RunOutcome::Cancelled => {
                let error = if externally_cancelled {
                    "cancelled by the user".to_string()
                } else {
                    "cancelled".to_string()
                };
                self.inner
                    .store
                    .finish_run(
                        run.id,
                        TaskRunStatus::Cancelled,
                        finished,
                        Some(error.clone()),
                        JsonValue::Null,
                    )
                    .await?;
                let mut updated = latest.clone();
                updated.last_error = Some(error);
                updated.updated_at = finished;
                if externally_cancelled {
                    updated.status = TaskStatus::Cancelled;
                    updated.paused = false;
                    updated.spec.enabled = false;
                    updated.next_run_at = None;
                } else if task.spec.trigger.is_recurring() {
                    updated.next_run_at =
                        next_after_slot(&updated.spec.trigger, run.scheduled_for, finished);
                    updated.status = if updated.next_run_at.is_none() {
                        TaskStatus::Cancelled
                    } else if updated.paused || !updated.spec.enabled {
                        TaskStatus::Paused
                    } else {
                        TaskStatus::Scheduled
                    };
                } else {
                    // A one-shot run cancelled from the dashboard ends cancelled; the task itself
                    // stays scheduled only if it was not cancelled via scheduler.cancel.
                    updated.status = TaskStatus::Cancelled;
                    updated.spec.enabled = false;
                    updated.next_run_at = None;
                }
                self.inner.store.update_task(updated).await?;
                self.audit(
                    "scheduler.run",
                    ACTOR,
                    AuditOutcome::Denied,
                    json_map! {
                        "task_id" => task.id.to_string(),
                        "run_id" => run.id.to_string(),
                        "kind" => task.spec.kind.clone(),
                        "scheduled_for" => run.scheduled_for.to_wire(),
                        "attempt" => run.attempt,
                        "status" => "cancelled",
                    },
                )
                .await;
            }
            RunOutcome::Failed(error) => {
                if externally_cancelled {
                    let message = "cancelled by the user".to_string();
                    self.inner
                        .store
                        .finish_run(
                            run.id,
                            TaskRunStatus::Cancelled,
                            finished,
                            Some(message.clone()),
                            JsonValue::Null,
                        )
                        .await?;
                    let mut updated = latest.clone();
                    updated.status = TaskStatus::Cancelled;
                    updated.paused = false;
                    updated.spec.enabled = false;
                    updated.next_run_at = None;
                    updated.last_error = Some(message);
                    updated.updated_at = finished;
                    self.inner.store.update_task(updated).await?;
                    return Ok(());
                }
                self.inner
                    .store
                    .finish_run(
                        run.id,
                        TaskRunStatus::Failed,
                        finished,
                        Some(error.clone()),
                        JsonValue::Null,
                    )
                    .await?;
                let max_attempts = latest.spec.retry.max_attempts;
                if run.attempt < max_attempts {
                    // Retry the same slot row after the backoff.
                    let backoff = latest.spec.retry.backoff_seconds.max(0) as f64;
                    let mut updated = latest.clone();
                    updated.status = if updated.paused || !updated.spec.enabled {
                        TaskStatus::Paused
                    } else {
                        TaskStatus::Scheduled
                    };
                    updated.attempts = run.attempt;
                    updated.last_error = Some(error.clone());
                    updated.next_run_at = Some(finished.plus_seconds(backoff));
                    updated.updated_at = finished;
                    self.inner.store.update_task(updated).await?;
                    self.audit(
                        "scheduler.failed",
                        ACTOR,
                        AuditOutcome::Failure,
                        json_map! {
                            "task_id" => task.id.to_string(),
                            "run_id" => run.id.to_string(),
                            "kind" => task.spec.kind.clone(),
                            "scheduled_for" => run.scheduled_for.to_wire(),
                            "attempt" => run.attempt,
                            "will_retry" => true,
                            "error" => error,
                        },
                    )
                    .await;
                } else {
                    self.finalize_failure(&latest, &run, error, finished)
                        .await?;
                }
            }
        }
        Ok(())
    }

    /// A run failed with no attempts left: finalize the task, notify the app and audit.
    async fn finalize_failure(
        &self,
        task: &ScheduledTask,
        run: &TaskRun,
        error: String,
        finished: Timestamp,
    ) -> LaiResult<()> {
        let mut updated = task.clone();
        updated.run_count += 1;
        updated.last_run_at = Some(finished);
        updated.attempts = run.attempt;
        updated.last_error = Some(truncate_chars(&error, 2000));
        updated.updated_at = finished;
        if task.spec.trigger.is_recurring() {
            updated.next_run_at = next_after_slot(&task.spec.trigger, run.scheduled_for, finished);
            updated.status = if updated.next_run_at.is_none() {
                TaskStatus::Cancelled
            } else if updated.paused || !updated.spec.enabled {
                TaskStatus::Paused
            } else {
                TaskStatus::Scheduled
            };
        } else {
            updated.status = TaskStatus::Failed;
            updated.next_run_at = None;
        }
        self.inner.store.update_task(updated).await?;
        self.audit(
            "scheduler.failed",
            ACTOR,
            AuditOutcome::Failure,
            json_map! {
                "task_id" => task.id.to_string(),
                "run_id" => run.id.to_string(),
                "kind" => task.spec.kind.clone(),
                "scheduled_for" => run.scheduled_for.to_wire(),
                "attempt" => run.attempt,
                "will_retry" => false,
                "error" => error.clone(),
            },
        )
        .await;
        if let Some(notifications) = &self.inner.notifications {
            let body = format!(
                "{}: {}",
                truncate_chars(&display(&task.spec.name), 120),
                truncate_chars(&display(&error), 300)
            );
            let mut note = NewUINotification::new(
                UINotificationKind::TaskUpdate,
                "Scheduled task failed",
                truncate_chars(&body, 4096),
            );
            note.level = NotificationLevel::Error;
            note.task_id = Some(task.id);
            if let Err(err) = notifications.publish(note).await {
                warn!(target: "lai_core.application.scheduler", "could not notify failure: {}", err.message);
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------ audit

    async fn audit(
        &self,
        event_type: &str,
        actor: &str,
        outcome: AuditOutcome,
        details: lai_contracts::JsonMap,
    ) {
        let _ = self
            .inner
            .audit
            .record(AuditEvent::new(event_type, actor, outcome).with_details(details))
            .await;
    }
}

#[async_trait]
impl TaskTracker for SchedulerService {
    fn list(&self) -> Vec<lai_contracts::tasks::TaskInfo> {
        self.inner.tasks.list()
    }

    async fn cancel(&self, task_id: Uuid) -> bool {
        self.inner.tasks.cancel(task_id).await
    }
}

#[async_trait]
impl Component for SchedulerService {
    fn name(&self) -> &str {
        "scheduler"
    }

    async fn start(&self) -> LaiResult<()> {
        let me = Arc::new(self.clone());
        let task = tokio::spawn(me.run_loop());
        if let Some(old) = self
            .inner
            .loop_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(task)
        {
            old.abort();
        }
        Ok(())
    }

    async fn stop(&self) -> LaiResult<()> {
        let task = self
            .inner
            .loop_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
        // Running executions are aborted *without* their cancel signal: their run rows stay
        // `running` and an `agent_goal` run's agent task is not cancelled (waiting on it never
        // cancels it), so the next start recovers the run as `interrupted` and resumes the
        // agent task (never duplicates, never loses it).
        let running: Vec<RunningRun> = self
            .inner
            .running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, r)| r)
            .collect();
        for run in running {
            run.handle.abort();
        }
        Ok(())
    }

    async fn check_health(&self) -> HealthCheck {
        if !self.enabled() {
            HealthCheck::ok_with("disabled (scheduler.enabled off)")
        } else if self.suspended() {
            HealthCheck::ok_with("suspended (system asleep)")
        } else {
            HealthCheck::ok_with(format!("{} running", self.running_count()))
        }
    }
}

/// The allowlisted task kinds (`scheduler.list` includes them for the UI).
pub fn task_kinds() -> Vec<lai_contracts::components::scheduler::TaskKindInfo> {
    let _ = TASK_KINDS;
    lai_contracts::components::scheduler::task_kind_infos()
}
