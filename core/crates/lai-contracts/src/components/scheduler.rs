//! Task Scheduler: persistent background jobs (one-shot and recurring).

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::base::{JsonMap, Timestamp};
use crate::errors::LaiResult;

crate::str_enum! {
    pub enum TaskStatus {
        Scheduled = "scheduled",
        Running = "running",
        Succeeded = "succeeded",
        Failed = "failed",
        Cancelled = "cancelled",
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskTrigger {
    #[serde(default)]
    pub run_at: Option<Timestamp>,
    /// Greater than 0.
    #[serde(default)]
    pub interval_seconds: Option<i64>,
    /// At most 128 characters.
    #[serde(default)]
    pub cron: Option<String>,
}

fn default_max_runtime_seconds() -> i64 {
    600
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskSpec {
    /// 1..=128 characters.
    pub name: String,
    /// 1..=64 characters.
    pub kind: String,
    pub trigger: TaskTrigger,
    #[serde(default)]
    pub arguments: JsonMap,
    /// Greater than 0.
    #[serde(default = "default_max_runtime_seconds")]
    pub max_runtime_seconds: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduledTask {
    pub id: Uuid,
    pub spec: TaskSpec,
    pub status: TaskStatus,
    pub next_run_at: Option<Timestamp>,
    pub last_run_at: Option<Timestamp>,
}

#[async_trait]
pub trait TaskScheduler: Send + Sync {
    async fn schedule(&self, spec: TaskSpec) -> LaiResult<ScheduledTask>;
    async fn cancel(&self, task_id: Uuid) -> LaiResult<()>;
    async fn list_tasks(&self) -> LaiResult<Vec<ScheduledTask>>;
}
