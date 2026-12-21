//! Long-running operations visible in the task dashboard (and cancellable from it).

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::base::Timestamp;

crate::str_enum! {
    pub enum TaskKind {
        ModelLoad = "model_load",
        ModelUnload = "model_unload",
        ModelSwitch = "model_switch",
        Generation = "generation",
        ApprovalWait = "approval_wait",
        AgentTask = "agent_task",
        Consolidation = "consolidation",
        ScheduledTask = "scheduled_task",
    }
}

crate::str_enum! {
    pub enum TaskState {
        Queued = "queued",
        Running = "running",
        Cancelling = "cancelling",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskInfo {
    pub id: Uuid,
    pub kind: TaskKind,
    /// At most 200 characters.
    pub title: String,
    pub state: TaskState,
    pub started_at: Timestamp,
    pub request_id: Option<Uuid>,
    pub client_name: Option<String>,
    pub cancellable: bool,
    #[serde(default)]
    pub detail: Option<String>,
}

#[async_trait]
pub trait TaskTracker: Send + Sync {
    fn list(&self) -> Vec<TaskInfo>;
    async fn cancel(&self, task_id: Uuid) -> bool;
}
