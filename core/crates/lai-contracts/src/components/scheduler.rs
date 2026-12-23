//! Task Scheduler (Phase 7): persistent one-shot and recurring background jobs.
//!
//! Tasks are stored in SQLite (`scheduled_tasks`) and every execution occupies one slot row in
//! `scheduled_task_runs` with `UNIQUE(task_id, scheduled_for)`. A slot is claimed inside a
//! `BEGIN IMMEDIATE` transaction, so a restart, a sleep/wake cycle or two racing callers can never
//! run the same slot twice.
//!
//! Kinds are a fixed allowlist (`agent_goal`, `backup`, `reminder`); each kind's arguments are
//! validated by its own strict model. Triggers are one-shot (`run_at`), fixed interval
//! (`interval_seconds`) or a 5-field cron expression (`cron`) interpreted in `timezone`.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::base::{JsonMap, JsonValue, Timestamp};
use crate::errors::{LaiError, LaiResult};

pub const DEFAULT_TIMEZONE: &str = "Asia/Seoul";
pub const DEFAULT_MAX_RUNTIME_SECONDS: i64 = 600;
pub const DEFAULT_MAX_ATTEMPTS: i64 = 3;
pub const DEFAULT_BACKOFF_SECONDS: i64 = 60;
pub const DEFAULT_PRIORITY: i64 = 3;
/// Longest accepted interval (one year).
pub const MAX_INTERVAL_SECONDS: i64 = 31_536_000;
pub const MAX_CRON_CHARS: usize = 128;
pub const MAX_NAME_CHARS: usize = 128;
pub const MAX_KIND_CHARS: usize = 64;
pub const MAX_IDEMPOTENCY_KEY_CHARS: usize = 128;
pub const MAX_GOAL_CHARS: usize = 4_000;
pub const MAX_REMINDER_TITLE_CHARS: usize = 200;
pub const MAX_REMINDER_BODY_CHARS: usize = 1_000;
pub const MAX_RUNS_LIMIT: i64 = 200;

crate::str_enum! {
    /// Lifecycle status of a scheduled task.
    pub enum TaskStatus {
        Scheduled = "scheduled",
        Running = "running",
        Succeeded = "succeeded",
        Failed = "failed",
        Cancelled = "cancelled",
        Paused = "paused",
        Interrupted = "interrupted",
        Skipped = "skipped",
    }
}

crate::str_enum! {
    /// Outcome of one execution slot.
    pub enum TaskRunStatus {
        Running = "running",
        Succeeded = "succeeded",
        Failed = "failed",
        Skipped = "skipped",
        Interrupted = "interrupted",
        Cancelled = "cancelled",
    }
}

fn default_timezone() -> String {
    DEFAULT_TIMEZONE.to_string()
}

fn default_max_runtime_seconds() -> i64 {
    DEFAULT_MAX_RUNTIME_SECONDS
}

fn default_priority() -> i64 {
    DEFAULT_PRIORITY
}

fn d_true() -> bool {
    true
}

fn default_max_attempts() -> i64 {
    DEFAULT_MAX_ATTEMPTS
}

fn default_backoff_seconds() -> i64 {
    DEFAULT_BACKOFF_SECONDS
}

/// When a task runs: exactly one of `run_at`, `interval_seconds` or `cron`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskTrigger {
    /// One-shot: the instant to run at (an RFC 3339 time with an offset).
    #[serde(default)]
    pub run_at: Option<Timestamp>,
    /// Recurring: every this many seconds (> 0).
    #[serde(default)]
    pub interval_seconds: Option<i64>,
    /// Recurring: a standard 5-field cron expression (`minute hour day-of-month month day-of-week`).
    #[serde(default)]
    pub cron: Option<String>,
    /// IANA time zone the cron expression is read in (also shown in the UI).
    #[serde(default = "default_timezone")]
    pub timezone: String,
}

impl Default for TaskTrigger {
    fn default() -> Self {
        Self {
            run_at: None,
            interval_seconds: None,
            cron: None,
            timezone: default_timezone(),
        }
    }
}

impl TaskTrigger {
    pub fn is_recurring(&self) -> bool {
        self.interval_seconds.is_some() || self.cron.is_some()
    }

    pub fn validate(&self) -> LaiResult<()> {
        let set = usize::from(self.run_at.is_some())
            + usize::from(self.interval_seconds.is_some())
            + usize::from(self.cron.is_some());
        if set != 1 {
            return Err(LaiError::validation(
                "exactly one of run_at, interval_seconds or cron must be set",
            ));
        }
        if let Some(interval) = self.interval_seconds {
            if !(1..=MAX_INTERVAL_SECONDS).contains(&interval) {
                return Err(LaiError::validation(format!(
                    "interval_seconds must be between 1 and {MAX_INTERVAL_SECONDS}"
                ))
                .detail("interval_seconds", interval));
            }
        }
        if let Some(cron) = &self.cron {
            let n = cron.chars().count();
            if n == 0 || n > MAX_CRON_CHARS {
                return Err(LaiError::validation(format!(
                    "cron must be 1..={MAX_CRON_CHARS} characters"
                )));
            }
        }
        if self.timezone.is_empty() || self.timezone.parse::<chrono_tz::Tz>().is_err() {
            return Err(
                LaiError::validation("timezone must be a known IANA time zone")
                    .detail("timezone", self.timezone.clone()),
            );
        }
        Ok(())
    }
}

/// How many times a failed run is retried and how long to wait between attempts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetryPolicy {
    /// 1..=5 (1 = no retry).
    #[serde(default = "default_max_attempts")]
    pub max_attempts: i64,
    /// 0..=86400 seconds between attempts.
    #[serde(default = "default_backoff_seconds")]
    pub backoff_seconds: i64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: default_max_attempts(),
            backoff_seconds: default_backoff_seconds(),
        }
    }
}

impl RetryPolicy {
    pub fn validate(&self) -> LaiResult<()> {
        if !(1..=5).contains(&self.max_attempts) {
            return Err(LaiError::validation("max_attempts must be between 1 and 5")
                .detail("max_attempts", self.max_attempts));
        }
        if !(0..=86_400).contains(&self.backoff_seconds) {
            return Err(
                LaiError::validation("backoff_seconds must be between 0 and 86400")
                    .detail("backoff_seconds", self.backoff_seconds),
            );
        }
        Ok(())
    }
}

/// Everything needed to create a scheduled task.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskSpec {
    /// 1..=128 characters.
    pub name: String,
    /// One of `agent_goal`, `backup`, `reminder` (1..=64 characters; the allowlist is checked by
    /// the scheduler service).
    pub kind: String,
    pub trigger: TaskTrigger,
    #[serde(default)]
    pub arguments: JsonMap,
    /// Greater than 0.
    #[serde(default = "default_max_runtime_seconds")]
    pub max_runtime_seconds: i64,
    /// After this instant the task is cancelled instead of run.
    #[serde(default)]
    pub expires_at: Option<Timestamp>,
    /// 1..=5 (higher runs first when several are due).
    #[serde(default = "default_priority")]
    pub priority: i64,
    #[serde(default = "d_true")]
    pub enabled: bool,
    #[serde(default)]
    pub retry: RetryPolicy,
    /// At most 128 characters; creating a second task with the same key is refused.
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

impl TaskSpec {
    pub fn new(name: impl Into<String>, kind: impl Into<String>, trigger: TaskTrigger) -> Self {
        Self {
            name: name.into(),
            kind: kind.into(),
            trigger,
            arguments: JsonMap::new(),
            max_runtime_seconds: DEFAULT_MAX_RUNTIME_SECONDS,
            expires_at: None,
            priority: DEFAULT_PRIORITY,
            enabled: true,
            retry: RetryPolicy::default(),
            idempotency_key: None,
        }
    }

    pub fn validate(&self) -> LaiResult<()> {
        let n = self.name.chars().count();
        if n == 0 || n > MAX_NAME_CHARS {
            return Err(LaiError::validation(format!(
                "name must be 1..={MAX_NAME_CHARS} characters"
            )));
        }
        let k = self.kind.chars().count();
        if k == 0 || k > MAX_KIND_CHARS {
            return Err(LaiError::validation(format!(
                "kind must be 1..={MAX_KIND_CHARS} characters"
            )));
        }
        self.trigger.validate()?;
        if self.max_runtime_seconds <= 0 {
            return Err(
                LaiError::validation("max_runtime_seconds must be greater than 0")
                    .detail("max_runtime_seconds", self.max_runtime_seconds),
            );
        }
        if !(1..=5).contains(&self.priority) {
            return Err(LaiError::validation("priority must be between 1 and 5")
                .detail("priority", self.priority));
        }
        self.retry.validate()?;
        if let Some(key) = &self.idempotency_key {
            let n = key.chars().count();
            if n == 0 || n > MAX_IDEMPOTENCY_KEY_CHARS {
                return Err(LaiError::validation(format!(
                    "idempotency_key must be 1..={MAX_IDEMPOTENCY_KEY_CHARS} characters"
                )));
            }
        }
        Ok(())
    }
}

/// Fields `scheduler.update` may change. Omitted fields (`None`) stay as they are.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskUpdate {
    pub task_id: Uuid,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub trigger: Option<TaskTrigger>,
    #[serde(default)]
    pub arguments: Option<JsonMap>,
    #[serde(default)]
    pub priority: Option<i64>,
    /// `false` pauses the task, `true` resumes it.
    #[serde(default)]
    pub enabled: Option<bool>,
    /// `true` pauses the task, `false` resumes it (must agree with `enabled` when both are set).
    #[serde(default)]
    pub paused: Option<bool>,
    /// Present with a timestamp: set it; `null`: clear it; omitted: keep it.
    #[serde(default, deserialize_with = "deserialize_some")]
    pub expires_at: Option<Option<Timestamp>>,
    /// `true` clears the stored `expires_at` (equivalent to sending `expires_at: null`, but
    /// expressible from Swift's synthesized `Codable`, where a `nil` optional is omitted).
    /// Cannot be combined with a timestamp in `expires_at`.
    #[serde(default)]
    pub clear_expires_at: bool,
    #[serde(default)]
    pub retry: Option<RetryPolicy>,
    #[serde(default)]
    pub max_runtime_seconds: Option<i64>,
}

/// Distinguishes an omitted field (`None`) from an explicit `null` (`Some(None)`).
fn deserialize_some<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    T::deserialize(deserializer).map(Some)
}

impl TaskUpdate {
    /// Validation that does not need the stored task.
    pub fn validate_basic(&self) -> LaiResult<()> {
        if let Some(name) = &self.name {
            let n = name.chars().count();
            if n == 0 || n > MAX_NAME_CHARS {
                return Err(LaiError::validation(format!(
                    "name must be 1..={MAX_NAME_CHARS} characters"
                )));
            }
        }
        if let Some(trigger) = &self.trigger {
            trigger.validate()?;
        }
        if let Some(priority) = self.priority {
            if !(1..=5).contains(&priority) {
                return Err(LaiError::validation("priority must be between 1 and 5")
                    .detail("priority", priority));
            }
        }
        if let Some(retry) = &self.retry {
            retry.validate()?;
        }
        if let Some(max) = self.max_runtime_seconds {
            if max <= 0 {
                return Err(
                    LaiError::validation("max_runtime_seconds must be greater than 0")
                        .detail("max_runtime_seconds", max),
                );
            }
        }
        if let (Some(enabled), Some(paused)) = (self.enabled, self.paused) {
            if paused != !enabled {
                return Err(LaiError::validation(
                    "enabled and paused disagree (paused must be true exactly when enabled is false)",
                ));
            }
        }
        if self.clear_expires_at && matches!(self.expires_at, Some(Some(_))) {
            return Err(LaiError::validation(
                "clear_expires_at cannot be combined with an expires_at timestamp",
            ));
        }
        Ok(())
    }

    /// The requested paused state, from `paused` or `enabled`.
    pub fn requested_paused(&self) -> Option<bool> {
        self.paused.or(self.enabled.map(|e| !e))
    }
}

/// A stored scheduled task.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduledTask {
    pub id: Uuid,
    pub spec: TaskSpec,
    pub status: TaskStatus,
    /// The task is paused (equivalent to `spec.enabled == false`).
    pub paused: bool,
    pub next_run_at: Option<Timestamp>,
    pub last_run_at: Option<Timestamp>,
    /// Attempts used by the current or last run.
    pub attempts: i64,
    #[serde(default)]
    pub last_error: Option<String>,
    pub run_count: i64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// One execution slot of a task (`scheduled_task_runs`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskRun {
    pub id: Uuid,
    pub task_id: Uuid,
    /// The slot this run belongs to. `(task_id, scheduled_for)` is unique.
    pub scheduled_for: Timestamp,
    pub attempt: i64,
    pub status: TaskRunStatus,
    pub started_at: Timestamp,
    #[serde(default)]
    pub finished_at: Option<Timestamp>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub result: JsonValue,
    /// The agent task an `agent_goal` run started (resumed after a restart).
    #[serde(default)]
    pub agent_task_id: Option<Uuid>,
}

/// One task kind the scheduler accepts, with the JSON Schema of its arguments for the UI.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskKindInfo {
    pub id: String,
    pub title: String,
    pub description: String,
    pub arguments_schema: JsonMap,
}

// --------------------------------------------------------------------------- kind arguments

/// Arguments of an `agent_goal` task.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentGoalArgs {
    /// 1..=4000 characters.
    pub goal: String,
    #[serde(default)]
    pub session_id: Option<Uuid>,
    /// At most 32 tool names of 1..=64 characters.
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,
    /// 1..=100.
    #[serde(default)]
    pub max_steps: Option<i64>,
}

/// Arguments of a `backup` task: none.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupArgs {}

/// Arguments of a `reminder` task (posted as a notification).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReminderArgs {
    /// 1..=200 characters.
    pub title: String,
    /// At most 1000 characters.
    #[serde(default)]
    pub body: String,
}

/// Validated arguments of one task kind.
#[derive(Clone, Debug, PartialEq)]
pub enum TaskKindArgs {
    AgentGoal(AgentGoalArgs),
    Backup(BackupArgs),
    Reminder(ReminderArgs),
}

/// The task kind allowlist, in a fixed order.
pub const TASK_KINDS: &[&str] = &["agent_goal", "backup", "reminder"];

fn schema(value: JsonValue) -> JsonMap {
    value
        .as_object()
        .cloned()
        .expect("a schema is a JSON object")
}

/// Descriptions and argument schemas of the allowlisted task kinds.
pub fn task_kind_infos() -> Vec<TaskKindInfo> {
    vec![
        TaskKindInfo {
            id: "agent_goal".into(),
            title: "Agent goal".into(),
            description: "Run an agent task with a goal. Side-effect tools still need the user's approval; a scheduled task cannot approve anything on its own.".into(),
            arguments_schema: schema(serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["goal"],
                "properties": {
                    "goal": {"type": "string", "minLength": 1, "maxLength": MAX_GOAL_CHARS},
                    "session_id": {
                        "anyOf": [{"type": "string", "format": "uuid"}, {"type": "null"}],
                        "default": null
                    },
                    "allowed_tools": {
                        "anyOf": [
                            {
                                "type": "array",
                                "items": {"type": "string", "minLength": 1, "maxLength": 64},
                                "maxItems": 32
                            },
                            {"type": "null"}
                        ],
                        "default": null
                    },
                    "max_steps": {
                        "anyOf": [
                            {"type": "integer", "minimum": 1, "maximum": 100},
                            {"type": "null"}
                        ],
                        "default": null
                    }
                }
            })),
        },
        TaskKindInfo {
            id: "backup".into(),
            title: "Database backup".into(),
            description: "Create a verified backup of the assistant's SQLite database.".into(),
            arguments_schema: schema(serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {}
            })),
        },
        TaskKindInfo {
            id: "reminder".into(),
            title: "Reminder".into(),
            description: "Show a notification in the app at the scheduled time.".into(),
            arguments_schema: schema(serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["title"],
                "properties": {
                    "title": {"type": "string", "minLength": 1, "maxLength": MAX_REMINDER_TITLE_CHARS},
                    "body": {"type": "string", "maxLength": MAX_REMINDER_BODY_CHARS, "default": ""}
                }
            })),
        },
    ]
}

/// Validate `arguments` against the allowlisted `kind`'s strict model.
pub fn parse_task_arguments(kind: &str, arguments: &JsonMap) -> LaiResult<TaskKindArgs> {
    let value = JsonValue::Object(arguments.clone());
    match kind {
        "agent_goal" => {
            let parsed: AgentGoalArgs = serde_json::from_value(value).map_err(|e| {
                LaiError::validation(format!("invalid agent_goal arguments: {e}"))
                    .detail("kind", kind)
            })?;
            let n = parsed.goal.chars().count();
            if n == 0 || n > MAX_GOAL_CHARS {
                return Err(LaiError::validation(format!(
                    "goal must be 1..={MAX_GOAL_CHARS} characters"
                ))
                .detail("kind", kind));
            }
            if let Some(tools) = &parsed.allowed_tools {
                if tools.len() > 32 {
                    return Err(
                        LaiError::validation("allowed_tools allows at most 32 tools")
                            .detail("kind", kind),
                    );
                }
                for tool in tools {
                    let n = tool.chars().count();
                    if n == 0 || n > 64 {
                        return Err(LaiError::validation(
                            "each allowed_tools entry must be 1..=64 characters",
                        )
                        .detail("kind", kind));
                    }
                }
            }
            if let Some(steps) = parsed.max_steps {
                if !(1..=100).contains(&steps) {
                    return Err(LaiError::validation("max_steps must be between 1 and 100")
                        .detail("kind", kind));
                }
            }
            Ok(TaskKindArgs::AgentGoal(parsed))
        }
        "backup" => {
            let parsed: BackupArgs = serde_json::from_value(value).map_err(|e| {
                LaiError::validation(format!("backup takes no arguments: {e}")).detail("kind", kind)
            })?;
            Ok(TaskKindArgs::Backup(parsed))
        }
        "reminder" => {
            let parsed: ReminderArgs = serde_json::from_value(value).map_err(|e| {
                LaiError::validation(format!("invalid reminder arguments: {e}"))
                    .detail("kind", kind)
            })?;
            let n = parsed.title.chars().count();
            if n == 0 || n > MAX_REMINDER_TITLE_CHARS {
                return Err(LaiError::validation(format!(
                    "title must be 1..={MAX_REMINDER_TITLE_CHARS} characters"
                ))
                .detail("kind", kind));
            }
            if parsed.body.chars().count() > MAX_REMINDER_BODY_CHARS {
                return Err(LaiError::validation(format!(
                    "body must be at most {MAX_REMINDER_BODY_CHARS} characters"
                ))
                .detail("kind", kind));
            }
            Ok(TaskKindArgs::Reminder(parsed))
        }
        other => Err(LaiError::validation(format!("unknown task kind {other:?}"))
            .detail("kind", other.to_string())
            .detail("allowed", TASK_KINDS.join(","))),
    }
}

// --------------------------------------------------------------------------- traits

/// The Task Scheduler interface used by IPC handlers and tools.
#[async_trait]
pub trait TaskScheduler: Send + Sync {
    async fn schedule(&self, spec: TaskSpec) -> LaiResult<ScheduledTask>;
    async fn update(&self, update: TaskUpdate) -> LaiResult<ScheduledTask>;
    async fn cancel(&self, task_id: Uuid) -> LaiResult<ScheduledTask>;
    async fn list_tasks(&self) -> LaiResult<Vec<ScheduledTask>>;
    async fn runs(&self, task_id: Option<Uuid>, limit: i64) -> LaiResult<Vec<TaskRun>>;
}

/// Persistent storage of tasks and their execution slots (SQLite implementation in
/// `lai-infra-db`).
#[async_trait]
pub trait SchedulerStore: Send + Sync {
    /// Insert a task (with its computed `next_run_at`). A duplicate `idempotency_key` is refused
    /// with `CONFLICT`.
    async fn create_task(&self, task: ScheduledTask) -> LaiResult<ScheduledTask>;
    async fn get_task(&self, task_id: Uuid) -> LaiResult<Option<ScheduledTask>>;
    async fn update_task(&self, task: ScheduledTask) -> LaiResult<bool>;
    async fn list_tasks(&self) -> LaiResult<Vec<ScheduledTask>>;
    async fn delete_task(&self, task_id: Uuid) -> LaiResult<bool>;

    /// Claim `(task_id, scheduled_for)` inside a `BEGIN IMMEDIATE` transaction.
    ///
    /// * No run row for the slot yet: insert a new `running` row with `attempt = 1`.
    /// * The slot row exists in `failed` or `interrupted` and `attempt < max_attempts`: run the
    ///   same row again with `attempt + 1`.
    /// * The slot is already running or finished (success, cancelled, skipped) or out of
    ///   attempts: `None` (another caller got it; nothing runs).
    ///
    /// On success the task row becomes `running`, `last_run_at = now`, `attempts = run.attempt`
    /// and `next_run_at = NULL` (no second pick while it runs).
    async fn claim_slot(
        &self,
        task_id: Uuid,
        scheduled_for: Timestamp,
        max_attempts: i64,
        now: Timestamp,
    ) -> LaiResult<Option<TaskRun>>;

    /// Record a skipped slot (e.g. `battery`). A slot that already has a row is left untouched
    /// and `false` is returned.
    async fn record_skipped(
        &self,
        task_id: Uuid,
        scheduled_for: Timestamp,
        reason: &str,
        now: Timestamp,
    ) -> LaiResult<bool>;

    async fn run_for_slot(
        &self,
        task_id: Uuid,
        scheduled_for: Timestamp,
    ) -> LaiResult<Option<TaskRun>>;
    async fn get_run(&self, run_id: Uuid) -> LaiResult<Option<TaskRun>>;
    async fn set_run_agent_task(&self, run_id: Uuid, agent_task_id: Uuid) -> LaiResult<()>;
    async fn finish_run(
        &self,
        run_id: Uuid,
        status: TaskRunStatus,
        now: Timestamp,
        error: Option<String>,
        result: JsonValue,
    ) -> LaiResult<()>;
    /// After a crash: every `running` run becomes `interrupted` (finished at `now`) and its task
    /// status becomes `interrupted`. Returns the interrupted runs.
    async fn recover_running(&self, now: Timestamp) -> LaiResult<Vec<TaskRun>>;
    async fn list_runs(&self, task_id: Option<Uuid>, limit: i64) -> LaiResult<Vec<TaskRun>>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn trigger(value: serde_json::Value) -> TaskTrigger {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn triggers_are_mutually_exclusive_and_bounded() {
        assert!(trigger(json!({"run_at": "2026-12-22T09:00:00+09:00"}))
            .validate()
            .is_ok());
        assert!(trigger(json!({"interval_seconds": 60})).validate().is_ok());
        assert!(
            trigger(json!({"cron": "0 9 * * 1-5", "timezone": "Asia/Seoul"}))
                .validate()
                .is_ok()
        );
        assert!(trigger(json!({})).validate().is_err());
        assert!(
            trigger(json!({"interval_seconds": 60, "cron": "0 9 * * *"}))
                .validate()
                .is_err()
        );
        assert!(
            trigger(json!({"run_at": "2026-12-22T00:00:00Z", "interval_seconds": 5}))
                .validate()
                .is_err()
        );
        assert!(trigger(json!({"interval_seconds": 0})).validate().is_err());
        assert!(
            trigger(json!({"interval_seconds": MAX_INTERVAL_SECONDS + 1}))
                .validate()
                .is_err()
        );
        assert!(
            trigger(json!({"cron": "0 9 * * *", "timezone": "Mars/Olympus"}))
                .validate()
                .is_err()
        );
        assert!(trigger(json!({"cron": ""})).validate().is_err());
        assert_eq!(
            trigger(json!({"interval_seconds": 5})).timezone,
            "Asia/Seoul"
        );
        assert!(trigger(json!({"interval_seconds": 5})).is_recurring());
        assert!(!trigger(json!({"run_at": "2026-12-22T00:00:00Z"})).is_recurring());
    }

    #[test]
    fn spec_and_retry_constraints() {
        let mut spec = TaskSpec::new(
            "아침 알림",
            "reminder",
            trigger(json!({"interval_seconds": 60})),
        );
        assert!(spec.validate().is_ok());
        spec.priority = 6;
        assert!(spec.validate().is_err());
        spec.priority = 1;
        spec.retry.max_attempts = 0;
        assert!(spec.validate().is_err());
        spec.retry.max_attempts = 5;
        spec.retry.backoff_seconds = 86_401;
        assert!(spec.validate().is_err());
        spec.retry.backoff_seconds = 0;
        spec.max_runtime_seconds = 0;
        assert!(spec.validate().is_err());
        spec.max_runtime_seconds = 10;
        spec.idempotency_key = Some("k".repeat(129));
        assert!(spec.validate().is_err());
        let parsed: TaskSpec = serde_json::from_value(json!({
            "name": "n", "kind": "backup", "trigger": {"interval_seconds": 3600}
        }))
        .unwrap();
        assert_eq!(parsed.retry, RetryPolicy::default());
        assert_eq!(parsed.priority, 3);
        assert!(parsed.enabled);
        assert_eq!(parsed.max_runtime_seconds, 600);
    }

    #[test]
    fn update_distinguishes_null_from_omitted() {
        let omitted: TaskUpdate = serde_json::from_value(json!({"task_id": Uuid::nil()})).unwrap();
        assert_eq!(omitted.expires_at, None);
        let cleared: TaskUpdate =
            serde_json::from_value(json!({"task_id": Uuid::nil(), "expires_at": null})).unwrap();
        assert_eq!(cleared.expires_at, Some(None));
        let set: TaskUpdate = serde_json::from_value(
            json!({"task_id": Uuid::nil(), "expires_at": "2026-12-22T00:00:00Z"}),
        )
        .unwrap();
        assert!(matches!(set.expires_at, Some(Some(_))));
        let cleared_flag: TaskUpdate =
            serde_json::from_value(json!({"task_id": Uuid::nil(), "clear_expires_at": true}))
                .unwrap();
        assert!(cleared_flag.clear_expires_at);
        assert_eq!(cleared_flag.expires_at, None);
        assert!(cleared_flag.validate_basic().is_ok());
        let conflict = TaskUpdate {
            clear_expires_at: true,
            expires_at: Some(Some(Timestamp::now())),
            ..TaskUpdate::default()
        };
        assert!(conflict.validate_basic().is_err());
        assert_eq!(
            TaskUpdate {
                enabled: Some(false),
                paused: Some(true),
                ..TaskUpdate::default()
            }
            .requested_paused(),
            Some(true)
        );
        assert!(TaskUpdate {
            enabled: Some(false),
            paused: Some(false),
            ..TaskUpdate::default()
        }
        .validate_basic()
        .is_err());
    }

    #[test]
    fn kind_allowlist_and_arguments() {
        let ids: Vec<String> = task_kind_infos().into_iter().map(|k| k.id).collect();
        assert_eq!(ids, ["agent_goal", "backup", "reminder"]);
        assert!(parse_task_arguments(
            "agent_goal",
            &json!({"goal": "오늘 날짜 알려줘"})
                .as_object()
                .unwrap()
                .clone()
        )
        .is_ok());
        assert!(parse_task_arguments(
            "agent_goal",
            &json!({"goal": ""}).as_object().unwrap().clone()
        )
        .is_err());
        assert!(parse_task_arguments(
            "agent_goal",
            &json!({"goal": "x".repeat(4001)})
                .as_object()
                .unwrap()
                .clone()
        )
        .is_err());
        assert!(parse_task_arguments(
            "agent_goal",
            &json!({"goal": "x", "allowed_tools": vec!["a"; 33]})
                .as_object()
                .unwrap()
                .clone()
        )
        .is_err());
        assert!(parse_task_arguments("backup", &json!({}).as_object().unwrap().clone()).is_ok());
        assert!(parse_task_arguments(
            "backup",
            &json!({"path": "/tmp"}).as_object().unwrap().clone()
        )
        .is_err());
        assert!(parse_task_arguments(
            "reminder",
            &json!({"title": "물 마시기", "body": "한 잔"})
                .as_object()
                .unwrap()
                .clone()
        )
        .is_ok());
        assert!(parse_task_arguments(
            "reminder",
            &json!({"title": "x".repeat(201)})
                .as_object()
                .unwrap()
                .clone()
        )
        .is_err());
        let err = parse_task_arguments(
            "shell",
            &json!({"command": "id"}).as_object().unwrap().clone(),
        )
        .unwrap_err();
        assert_eq!(err.code, crate::errors::ErrorCode::ValidationFailed);
    }
}
