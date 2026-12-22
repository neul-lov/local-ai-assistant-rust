//! Agent Core: a persistent plan → execute → observe → evaluate loop over an allowlisted tool
//! registry.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::base::{JsonMap, JsonValue, Timestamp};
use crate::errors::{LaiError, LaiResult};

crate::str_enum! {
    pub enum ToolErrorCode {
        UnknownTool = "UNKNOWN_TOOL",
        ToolNotAllowed = "TOOL_NOT_ALLOWED",
        InvalidArguments = "INVALID_ARGUMENTS",
        Timeout = "TIMEOUT",
        PermissionDenied = "PERMISSION_DENIED",
        ToolFailed = "TOOL_FAILED",
        RateLimited = "RATE_LIMITED",
        ChainBlocked = "CHAIN_BLOCKED",
        RepeatedCall = "REPEATED_CALL",
        Cancelled = "CANCELLED",
        UserActive = "USER_ACTIVE",
        AutomationUnavailable = "AUTOMATION_UNAVAILABLE",
        ActionNotAllowed = "ACTION_NOT_ALLOWED",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    pub side_effect: bool,
    /// Every call needs a one-time approval the user confirms explicitly (cannot be undone).
    #[serde(default)]
    pub irreversible: bool,
    pub timeout_seconds: f64,
    pub arguments_schema: JsonMap,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolOutcome {
    pub tool: String,
    pub ok: bool,
    #[serde(default)]
    pub result: JsonValue,
    #[serde(default)]
    pub error_code: Option<ToolErrorCode>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub duration_ms: f64,
    /// The result carries content from outside the user's control (documents, model-written notes).
    #[serde(default)]
    pub untrusted: bool,
}

impl ToolOutcome {
    pub fn success(tool: impl Into<String>, result: JsonValue) -> Self {
        Self {
            tool: tool.into(),
            ok: true,
            result,
            error_code: None,
            error: None,
            duration_ms: 0.0,
            untrusted: false,
        }
    }

    pub fn failure(tool: impl Into<String>, code: ToolErrorCode, error: impl Into<String>) -> Self {
        Self {
            tool: tool.into(),
            ok: false,
            result: JsonValue::Null,
            error_code: Some(code),
            error: Some(error.into()),
            duration_ms: 0.0,
            untrusted: false,
        }
    }
}

crate::str_enum! {
    pub enum AgentTaskStatus {
        Queued = "queued",
        Running = "running",
        WaitingApproval = "waiting_approval",
        Interrupted = "interrupted",
        Cancelled = "cancelled",
        Succeeded = "succeeded",
        Failed = "failed",
    }
}

pub const TERMINAL_STATUSES: &[AgentTaskStatus] = &[
    AgentTaskStatus::Cancelled,
    AgentTaskStatus::Succeeded,
    AgentTaskStatus::Failed,
];
pub const RESUMABLE_STATUSES: &[AgentTaskStatus] = &[
    AgentTaskStatus::Interrupted,
    AgentTaskStatus::WaitingApproval,
];

impl AgentTaskStatus {
    pub fn is_terminal(&self) -> bool {
        TERMINAL_STATUSES.contains(self)
    }
    pub fn is_resumable(&self) -> bool {
        RESUMABLE_STATUSES.contains(self)
    }
}

crate::str_enum! {
    pub enum AgentPhase {
        Plan = "plan",
        Execute = "execute",
        Observe = "observe",
        Evaluate = "evaluate",
    }
}

crate::str_enum! {
    pub enum StepStatus {
        Started = "started",
        Completed = "completed",
        Failed = "failed",
        UnknownOutcome = "unknown_outcome",
    }
}

crate::str_enum! {
    /// `Literal["call_tool", "final_answer"]`.
    pub enum AgentAction {
        CallTool = "call_tool",
        FinalAnswer = "final_answer",
    }
}

/// What the model must answer each planning step (enforced by a JSON-schema grammar where the
/// engine supports it, validated here either way).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentDecision {
    pub thought: String,
    pub action: AgentAction,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub arguments: JsonMap,
    #[serde(default)]
    pub answer: Option<String>,
}

impl AgentDecision {
    /// The length limits Pydantic enforced (the decision comes from the model, not the wire).
    pub fn validate(&self) -> LaiResult<()> {
        let too_long = |value: &str, max: usize| value.chars().count() > max;
        if too_long(&self.thought, 2000) {
            return Err(LaiError::validation(
                "thought: String should have at most 2000 characters",
            ));
        }
        if self.tool.as_deref().is_some_and(|t| too_long(t, 64)) {
            return Err(LaiError::validation(
                "tool: String should have at most 64 characters",
            ));
        }
        if self.answer.as_deref().is_some_and(|a| too_long(a, 20_000)) {
            return Err(LaiError::validation(
                "answer: String should have at most 20000 characters",
            ));
        }
        Ok(())
    }
}

/// What an `agent.step` event says about the step (the full record is in `agent.get`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentStepDetail {
    /// plan: the model's short reasoning and what it decided.
    #[serde(default)]
    pub thought: Option<String>,
    #[serde(default)]
    pub action: Option<AgentAction>,
    /// plan / execute: the tool chosen or called.
    #[serde(default)]
    pub tool: Option<String>,
    /// execute: the validated arguments (as stored with the step).
    #[serde(default)]
    pub arguments: Option<JsonMap>,
    /// execute / plan failures.
    #[serde(default)]
    pub error_code: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    /// observe: the archived tool result, and whether it came from outside the user's control.
    #[serde(default)]
    pub event_id: Option<i64>,
    #[serde(default)]
    pub untrusted: Option<bool>,
    /// evaluate: whether the loop continues and why.
    #[serde(default)]
    pub continues: Option<bool>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentStepRecord {
    pub task_id: Uuid,
    pub seq: i64,
    pub phase: AgentPhase,
    pub status: StepStatus,
    pub tool: Option<String>,
    pub arguments: JsonValue,
    pub output: JsonValue,
    pub error_code: Option<String>,
    pub started_at: Timestamp,
    pub finished_at: Option<Timestamp>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentTaskRecord {
    pub id: Uuid,
    pub session_id: Option<Uuid>,
    pub goal: String,
    pub status: AgentTaskStatus,
    pub allowed_tools: Vec<String>,
    pub max_steps: i64,
    pub step_count: i64,
    pub tool_calls: i64,
    pub tainted: bool,
    pub answer: Option<String>,
    pub error_code: Option<String>,
    pub error: Option<String>,
    pub requested_by: String,
    pub resume_count: i64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub finished_at: Option<Timestamp>,
    /// The scheduled run (`scheduled_task_runs.id`) that started this task, when it was started by
    /// an `agent_goal` scheduled task. Written in the same INSERT as the task row so recovery can
    /// find the existing task even if the core died before writing the id back to the run row.
    /// Internal recovery link: not part of the IPC record (the wire format is unchanged).
    #[serde(default, skip_serializing)]
    pub scheduler_run_id: Option<Uuid>,
    /// Private content (screen, accounts) is part of the task: its model calls stay on this Mac.
    /// Internal, like `scheduler_run_id`.
    #[serde(default, skip_serializing)]
    pub local_only: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentTaskDetail {
    pub task: AgentTaskRecord,
    pub steps: Vec<AgentStepRecord>,
}

/// Keyword arguments of [`AgentStore::set_status`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StatusChange {
    pub answer: Option<String>,
    pub error_code: Option<String>,
    pub error: Option<String>,
    pub resumed: bool,
}

#[async_trait]
pub trait AgentStore: Send + Sync {
    /// Create a queued task. `scheduler_run_id` links an `agent_goal` scheduled run to its agent
    /// task atomically (at most one agent task per scheduled run).
    async fn create(
        &self,
        session_id: Option<Uuid>,
        goal: String,
        allowed_tools: Vec<String>,
        max_steps: i64,
        requested_by: String,
        scheduler_run_id: Option<Uuid>,
    ) -> LaiResult<AgentTaskRecord>;
    async fn get(&self, task_id: Uuid) -> LaiResult<Option<AgentTaskRecord>>;
    /// The agent task created for a scheduled run (`scheduler_run_id`), if any.
    async fn find_by_scheduler_run(&self, scheduler_run_id: Uuid) -> LaiResult<Option<Uuid>>;
    async fn detail(&self, task_id: Uuid) -> LaiResult<Option<AgentTaskDetail>>;
    async fn list(
        &self,
        statuses: Option<Vec<AgentTaskStatus>>,
        limit: i64,
    ) -> LaiResult<Vec<AgentTaskRecord>>;
    /// Change a task's status. Once a task holds a terminal status (cancelled, succeeded, failed)
    /// the stored row is final: the call leaves it unchanged and returns the stored record.
    async fn set_status(
        &self,
        task_id: Uuid,
        status: AgentTaskStatus,
        change: StatusChange,
    ) -> LaiResult<AgentTaskRecord>;
    async fn mark_tainted(&self, task_id: Uuid) -> LaiResult<()>;
    /// Keep the task, and the conversation it belongs to, on this Mac from now on (one way).
    async fn mark_local_only(&self, task_id: Uuid) -> LaiResult<()>;
    /// Write-ahead: the step row exists (status `started`) before the step runs. Returns `seq`.
    async fn begin_step(
        &self,
        task_id: Uuid,
        phase: AgentPhase,
        tool: Option<String>,
        arguments: JsonValue,
    ) -> LaiResult<i64>;
    async fn finish_step(
        &self,
        task_id: Uuid,
        seq: i64,
        status: StepStatus,
        output: JsonValue,
        error_code: Option<String>,
    ) -> LaiResult<()>;
    /// After a crash: running tasks become `interrupted`, unfinished steps `unknown_outcome`.
    async fn recover(&self) -> LaiResult<(i64, i64)>;
}
