//! Payloads of the Phase 2+ IPC messages (model runtime, chat, settings, tasks, approvals, power,
//! agent, long-term memory, context lifecycle, browser, UI push, screen, accounts).
//!
//! Kept apart from [`crate::ipc`] so the envelope module stays readable; every payload is a closed
//! schema. Field constraints are enforced by the JSON Schema the codec validates inbound frames
//! against; they are noted in the docs here.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::base::{JsonMap, JsonValue, Timestamp};
use crate::chat::{ChatRecord, ChatSessionInfo, MemoryStats};
use crate::components::routing::{RouteTaken, RoutingStatus};
use crate::components::accounts::{AccountInfo, AccountProvider};
use crate::components::agent_core::{
    AgentPhase, AgentStepDetail, AgentTaskDetail, AgentTaskRecord, AgentTaskStatus, StepStatus,
    ToolInfo,
};
use crate::components::automation::{
    AutomationAdapter, AutomationPermissionState, AutomationStatus,
};
use crate::components::browser::BrowserStatus;
use crate::components::context::{ConsolidationReport, ContextStatus};
use crate::components::embeddings::EmbeddingsStatus;
use crate::components::logins::SiteLogin;
use crate::components::memory::{
    ErasureReport, MemoryDetail, MemoryHit, MemoryProposal, MemoryQuery, MemoryWriteResult,
};
use crate::components::model_runtime::{
    FinishReason, InferenceParams, MemoryEstimate, ModelDescriptor, ModelStatus, SamplingOverrides,
};
use crate::components::native_ui::UIPushNotification;
use crate::components::permissions::{GrantScope, PendingApproval, PermissionGrant};
use crate::components::resources::ResourceSnapshot;
use crate::components::scheduler::{ScheduledTask, TaskKindInfo, TaskRun};
use crate::components::screen::{
    NativePermission, ScreenCaptureInfo, ScreenCaptureOutcome, ScreenStatus,
};
use crate::lifecycle::OverallHealth;
use crate::tasks::TaskInfo;

/// `ModelId = str` in Python.
pub type ModelId = String;

fn d_true() -> bool {
    true
}

// --------------------------------------------------------------------------- model

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelListPayload {
    #[serde(default = "d_true")]
    pub refresh: bool,
}

impl Default for ModelListPayload {
    fn default() -> Self {
        Self { refresh: true }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelListResultPayload {
    pub models: Vec<ModelDescriptor>,
    pub status: ModelStatus,
    pub budget_bytes: i64,
    pub hard_cap_bytes: i64,
    pub models_dir: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRefPayload {
    /// `MODEL_ID_PATTERN`.
    pub model_id: String,
    /// Omitted: use the saved inference settings.
    #[serde(default)]
    pub params: Option<InferenceParams>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelEstimateResultPayload {
    pub model_id: String,
    pub params: InferenceParams,
    pub estimate: MemoryEstimate,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelStatusPayload {
    pub status: ModelStatus,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRegisterCustomPayload {
    /// 1..=4096 characters.
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRegisteredPayload {
    pub model: ModelDescriptor,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelUnregisterCustomPayload {
    /// `MODEL_ID_PATTERN`.
    pub model_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemovedPayload {
    pub removed: bool,
}

// --------------------------------------------------------------------------- chat

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatSendPayload {
    /// Omitted: continue the most recent session (or start one).
    #[serde(default)]
    pub session_id: Option<Uuid>,
    /// 1..=100 000 characters.
    pub text: String,
    #[serde(default)]
    pub overrides: Option<SamplingOverrides>,
    /// Let the assistant use tools (web search, apps, ...) for this message when it needs them.
    /// Omitted: the `chat.tools_enabled` setting decides; `false` never uses tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_tools: Option<bool>,
    /// `true` keeps this message, and from now on its conversation, on this Mac.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_only: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatDeltaPayload {
    pub session_id: Uuid,
    pub index: i64,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatReplyPayload {
    pub session_id: Uuid,
    pub message_id: Option<i64>,
    pub text: String,
    pub finish_reason: FinishReason,
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub model_id: String,
    pub duration_ms: f64,
    /// The agent task that ran tools for this reply (its steps were sent as `agent.step` events
    /// with this request's id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_task_id: Option<Uuid>,
    /// Which model answered. Omitted when no model was needed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<RouteTaken>,
}

fn d_history_limit() -> i64 {
    100
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatHistoryPayload {
    #[serde(default)]
    pub session_id: Option<Uuid>,
    /// 1..=1000.
    #[serde(default = "d_history_limit")]
    pub limit: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatHistoryResultPayload {
    pub session: Option<ChatSessionInfo>,
    pub messages: Vec<ChatRecord>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatNewSessionPayload {
    /// At most 200 characters.
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatSessionPayload {
    pub session: ChatSessionInfo,
}

fn d_sessions_limit() -> i64 {
    50
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatSessionsPayload {
    /// 1..=500.
    #[serde(default = "d_sessions_limit")]
    pub limit: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatSessionsResultPayload {
    pub sessions: Vec<ChatSessionInfo>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatRenameSessionPayload {
    pub session_id: Uuid,
    /// `None` clears the title; otherwise 1..=200 characters.
    #[serde(default)]
    pub title: Option<String>,
}

// --------------------------------------------------------------------------- settings

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsGetPayload {
    /// At most 200 keys.
    #[serde(default)]
    pub keys: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingDescription {
    pub key: String,
    pub description: String,
    pub default: JsonValue,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsValuesPayload {
    pub values: JsonMap,
    pub definitions: Vec<SettingDescription>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsUpdatePayload {
    /// 1..=100 entries.
    pub values: JsonMap,
}

// --------------------------------------------------------------------------- tasks / approvals / permissions

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TasksListResultPayload {
    pub tasks: Vec<TaskInfo>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskCancelPayload {
    pub task_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskCancelResultPayload {
    pub task_id: Uuid,
    pub cancelled: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalsListResultPayload {
    pub approvals: Vec<PendingApproval>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalDecidePayload {
    pub approval_id: Uuid,
    pub allow: bool,
    #[serde(default)]
    pub scope: GrantScope,
    /// Required (true) to allow an approval whose `confirm` flag is set (irreversible action).
    #[serde(default)]
    pub confirm: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalDecidedPayload {
    pub approval_id: Uuid,
    pub allow: bool,
    pub scope: GrantScope,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionsListResultPayload {
    pub grants: Vec<PermissionGrant>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionRevokePayload {
    pub grant_id: Uuid,
}

// --------------------------------------------------------------------------- resources / dashboard / memory / power

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourcesSnapshotPayload {
    pub snapshot: ResourceSnapshot,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DashboardSnapshotPayload {
    pub model: ModelStatus,
    pub resources: ResourceSnapshot,
    pub tasks: Vec<TaskInfo>,
    pub approvals: Vec<PendingApproval>,
    pub health: OverallHealth,
    pub suspended: bool,
    pub generated_at: Timestamp,
    /// Omitted by a core without hybrid routing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<RoutingStatus>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryStatsPayload {
    pub stats: MemoryStats,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryClearedPayload {
    pub sessions_deleted: i64,
    pub messages_deleted: i64,
}

crate::str_enum! {
    /// `Literal["sleep", "wake"]`.
    pub enum PowerEvent {
        Sleep = "sleep",
        Wake = "wake",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PowerPayload {
    pub event: PowerEvent,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PowerAckPayload {
    pub event: PowerEvent,
    pub suspended: bool,
    pub cancelled_generations: i64,
    pub model_state: String,
}

// --------------------------------------------------------------------------- Phase 3: agent

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentRunPayload {
    /// 1..=4000 characters.
    pub goal: String,
    #[serde(default)]
    pub session_id: Option<Uuid>,
    /// Explicit allowlist for this task; `None` = every registered tool (all are safe built-ins).
    /// At most 32 names of 1..=64 characters.
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,
    /// 1..=100.
    #[serde(default)]
    pub max_steps: Option<i64>,
    /// `true` keeps the task's model calls on this Mac.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_only: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentTaskRefPayload {
    pub task_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentListPayload {
    #[serde(default)]
    pub statuses: Option<Vec<AgentTaskStatus>>,
    /// 1..=500.
    #[serde(default = "d_sessions_limit")]
    pub limit: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentStepEventPayload {
    pub task_id: Uuid,
    pub seq: i64,
    pub phase: AgentPhase,
    pub status: StepStatus,
    #[serde(default)]
    pub detail: AgentStepDetail,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentResultPayload {
    pub task: AgentTaskRecord,
}

/// `agent.run` / `agent.resume` answer at once; the task keeps running in the core. Progress
/// arrives as `agent.step` and `agent.task` events (to every connected client), and `agent.cancel`
/// stops it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentStartedPayload {
    pub task: AgentTaskRecord,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentListResultPayload {
    pub tasks: Vec<AgentTaskRecord>,
    pub tools: Vec<ToolInfo>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentDetailPayload {
    pub detail: AgentTaskDetail,
}

// --------------------------------------------------------------------------- Phase 3: long-term memory

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryRememberPayload {
    pub proposal: MemoryProposal,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemorySearchPayload {
    pub query: MemoryQuery,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryRefPayload {
    pub uid: Uuid,
}

fn d_update_reason() -> String {
    "corrected by the user".to_string()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryUpdatePayload {
    pub uid: Uuid,
    /// 1..=4000 characters.
    #[serde(default)]
    pub content: Option<String>,
    /// At most 2000 characters.
    #[serde(default)]
    pub object: Option<String>,
    /// In [0, 1].
    #[serde(default)]
    pub importance: Option<f64>,
    /// At most 32 tags (`^[^\s,]+$`, 1..=64 characters).
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    /// At most 500 characters.
    #[serde(default = "d_update_reason")]
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryRetractPayload {
    pub uid: Uuid,
    /// 1..=500 characters.
    pub reason: String,
}

crate::str_enum! {
    /// `Literal["memory", "session", "event", "task"]`.
    pub enum MemoryDeleteTarget {
        Memory = "memory",
        Session = "session",
        Event = "event",
        Task = "task",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryDeletePayload {
    pub target: MemoryDeleteTarget,
    /// 1..=64 characters.
    pub target_id: String,
    /// At most 500 characters.
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryExportPayload {
    #[serde(default = "d_true")]
    pub include_archive: bool,
    #[serde(default)]
    pub include_sensitive: bool,
}

impl Default for MemoryExportPayload {
    fn default() -> Self {
        Self {
            include_archive: true,
            include_sensitive: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryWriteResultPayload {
    pub result: MemoryWriteResult,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemorySearchResultPayload {
    pub hits: Vec<MemoryHit>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryDetailPayload {
    pub detail: MemoryDetail,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryErasedPayload {
    pub report: ErasureReport,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryExportedPayload {
    pub directory: String,
    pub files: Vec<String>,
    pub memories: i64,
    pub events: i64,
}

// --------------------------------------------------------------------------- Phase 3: context lifecycle

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextRefPayload {
    #[serde(default)]
    pub session_id: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextStatusResultPayload {
    pub status: ContextStatus,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextConsolidatedPayload {
    /// `None` when there was nothing to retire.
    pub report: Option<ConsolidationReport>,
    pub status: ContextStatus,
}

// ---------------------------------------------------------------------------- Phase 4: browser

/// `browser.sessions`: the browser's state. Its memory is outside the model memory budget.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserSessionsResultPayload {
    pub status: BrowserStatus,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserCloseSessionPayload {
    pub session_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserSessionClosedPayload {
    pub session_id: Uuid,
    pub closed: bool,
}

// ---------------------------------------------------------------------------- Phase 4: UI push

/// Subscribe this connection to core notifications. Unacknowledged ones newer than `after_seq`
/// (and not expired) come back in the reply; new ones arrive as `ui.notification` events.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UISubscribePayload {
    #[serde(default)]
    pub after_seq: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UISubscribedPayload {
    pub last_seq: i64,
    /// At most 500.
    pub notifications: Vec<UIPushNotification>,
    /// Pending approvals are denied when no app is subscribed for this long.
    pub disconnect_grace_seconds: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UINotificationPayload {
    pub notification: UIPushNotification,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UIAckPayload {
    /// 1..=500 sequence numbers, each at least 1.
    pub seqs: Vec<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UIAckedPayload {
    pub acked: i64,
}

// ---------------------------------------------------------------------------- Phase 5: screen

/// `screen.status`: the Screen Engine's state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenStatusResultPayload {
    pub status: ScreenStatus,
}

/// `screen.capture_now`: one capture attempt, now.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenCapturedPayload {
    pub outcome: ScreenCaptureOutcome,
    /// The kept capture (`captured`), or the previous one (`unchanged`); `None` when excluded.
    pub capture: Option<ScreenCaptureInfo>,
    /// The text of `capture`, as the model would see it (before the prompt cap); `None` when
    /// excluded or when its text was already discarded.
    pub text: Option<String>,
    /// Bundle id of the frontmost app.
    pub frontmost_app: Option<String>,
}

/// `screen.clear_history`: every kept capture is discarded.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenHistoryClearedPayload {
    pub cleared: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenRequestPermissionPayload {
    pub permission: NativePermission,
}

/// `screen.request_permission`: macOS shows its prompt at most once; after that the user grants
/// the permission in System Settings (`settings_url`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScreenPermissionResultPayload {
    pub permission: NativePermission,
    pub granted: bool,
    pub settings_url: String,
}

// ---------------------------------------------------------------------------- Phase 6: accounts

/// `accounts.list`: linked accounts (never a token).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountsListResultPayload {
    pub accounts: Vec<AccountInfo>,
    /// An OAuth client id is configured, so accounts can be linked.
    pub configured: bool,
    /// `accounts.read_only`: new links ask for read scopes only, and writes are refused.
    pub read_only: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountsBeginLinkPayload {
    pub provider: AccountProvider,
}

/// Open `authorization_url` in the browser; Google redirects to `redirect_uri` (127.0.0.1), then
/// call `accounts.complete_link`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountsLinkStartedPayload {
    pub link_id: Uuid,
    pub provider: AccountProvider,
    pub authorization_url: String,
    pub redirect_uri: String,
    pub scopes: Vec<String>,
    pub expires_at: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountsCompleteLinkPayload {
    pub link_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountInfoPayload {
    pub account: AccountInfo,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountRefPayload {
    pub account_id: Uuid,
}

/// `accounts.unlink`: the row, the Keychain items, the in-memory token and the account's
/// permission grants are removed; the token is revoked at Google when possible.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountsUnlinkedPayload {
    pub account_id: Uuid,
    pub removed: bool,
    pub revoked: bool,
    pub keychain_items_deleted: i64,
    pub grants_revoked: i64,
}

// ---------------------------------------------------------------------------- Phase 7: scheduler

/// `scheduler.list`: every scheduled task and the allowlisted task kinds (for the UI's create
/// form).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchedulerListResultPayload {
    pub tasks: Vec<ScheduledTask>,
    pub kinds: Vec<TaskKindInfo>,
}

/// `scheduler.create` / `scheduler.update` / `scheduler.cancel`: the task after the change.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchedulerTaskPayload {
    pub task: ScheduledTask,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchedulerTaskRefPayload {
    pub task_id: Uuid,
}

fn d_runs_limit() -> i64 {
    50
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchedulerRunsPayload {
    /// `None`: runs of every task.
    #[serde(default)]
    pub task_id: Option<Uuid>,
    /// 1..=200.
    #[serde(default = "d_runs_limit")]
    pub limit: i64,
}

impl Default for SchedulerRunsPayload {
    fn default() -> Self {
        Self {
            task_id: None,
            limit: d_runs_limit(),
        }
    }
}

/// `scheduler.runs`: execution slots, newest first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchedulerRunsResultPayload {
    pub runs: Vec<TaskRun>,
}

// ---------------------------------------------------------------------------- Phase 7: automation

/// `automation.status`: permission state, user activity, paused gate and helper state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutomationStatusResultPayload {
    pub status: AutomationStatus,
}

/// `automation.adapters`: the fixed allowlist of actions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutomationAdaptersResultPayload {
    pub adapters: Vec<AutomationAdapter>,
}

/// `automation.request_permission`: `accessibility` or a bundle id (e.g. `com.apple.Notes`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutomationRequestPermissionPayload {
    /// 1..=128 characters, `^[A-Za-z0-9._-]+$`.
    pub target: String,
}

/// `automation.request_permission`: the state after asking macOS.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutomationPermissionResultPayload {
    pub state: AutomationPermissionState,
}

// ---------------------------------------------------------------------------- Phase 8.5: embeddings

crate::str_enum! {
    /// `memory.reindex_embeddings` action.
    pub enum ReindexAction {
        Start = "start",
        Cancel = "cancel",
    }
}

/// `memory.reindex_embeddings`: start (or restart) the batch reindex, or cancel it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryReindexEmbeddingsPayload {
    #[serde(default = "d_reindex_action")]
    pub action: ReindexAction,
    /// Re-embed every memory, not only those without an up-to-date vector.
    #[serde(default)]
    pub force: bool,
}

fn d_reindex_action() -> ReindexAction {
    ReindexAction::Start
}

impl Default for MemoryReindexEmbeddingsPayload {
    fn default() -> Self {
        Self {
            action: ReindexAction::Start,
            force: false,
        }
    }
}

/// `memory.embeddings_status` / `memory.reindex_embeddings` result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryEmbeddingsStatusPayload {
    pub status: EmbeddingsStatus,
}

/// `web.set_key`: the Brave Search API key (`key` null removes it). Stored only in the Keychain.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSetKeyPayload {
    /// Only `brave`.
    pub provider: String,
    #[serde(default)]
    pub key: Option<String>,
}

/// `web.status` / `web.set_key` result. Never contains the key itself.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebStatusPayload {
    pub enabled: bool,
    /// The provider searches go to now: `wikipedia`, `brave` or `searxng`.
    pub provider: String,
    pub brave_key_saved: bool,
    #[serde(default)]
    pub searxng_url: Option<String>,
}

// --------------------------------------------------------------------------- hybrid routing

/// `routing.set_key`: the API key of a cloud provider (`key` null removes it). Stored only in the
/// Keychain, and sent only to that provider's address.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingSetKeyPayload {
    /// `groq`, `openrouter`, `gemini` or `custom`.
    pub provider: String,
    #[serde(default)]
    pub key: Option<String>,
}

impl std::fmt::Debug for RoutingSetKeyPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoutingSetKeyPayload")
            .field("provider", &self.provider)
            .field("key", &self.key.as_ref().map(|_| "***"))
            .finish()
    }
}

/// `chat.presence`: whether a chat window is open. Open warms the tiny model up; closed frees its
/// memory at once.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatPresencePayload {
    pub open: bool,
}

/// `chat.set_local_only`: keep this conversation on this Mac from now on (one way).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChatSessionRefPayload {
    pub session_id: Uuid,
}

/// `routing.status` / `routing.set_key` / `chat.presence` result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingStatusPayload {
    pub status: RoutingStatus,
}

// --------------------------------------------------------------------------- website sign-ins

/// `logins.save`: add a website sign-in, or change the one with this `id`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginsSavePayload {
    #[serde(default)]
    pub id: Option<Uuid>,
    pub name: String,
    pub login_url: String,
    pub username: String,
    /// Goes to the Keychain only. Null keeps the saved password.
    #[serde(default)]
    pub password: Option<String>,
    pub agent_access: bool,
}

impl std::fmt::Debug for LoginsSavePayload {
    /// Never shows the password or the user name.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginsSavePayload")
            .field("id", &self.id)
            .field("login_url", &self.login_url)
            .field("password", &self.password.as_ref().map(|_| "***"))
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginRefPayload {
    pub id: Uuid,
}

/// `logins.finish`: keep the session of the open sign-in window, or (`cancel`) close it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginsFinishPayload {
    #[serde(default)]
    pub cancel: bool,
}

/// The open sign-in window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginWindowPayload {
    pub login_id: Uuid,
    pub page_origin: Option<String>,
    /// The page shows a sign-in form.
    pub sign_in_form: bool,
    pub filled_username: bool,
    pub filled_password: bool,
    /// An automatic sign-in: what it waits for (`null`: the user signs in in the window).
    /// `working`, `code`, `number`, `approve`, `choice`, `captcha`, `refused`.
    #[serde(default)]
    pub step: Option<String>,
    /// `number`: the number to tap on the phone.
    #[serde(default)]
    pub number: Option<String>,
    /// A few lines of what the page says (the site's words, shown to the user only).
    #[serde(default)]
    pub message: Option<String>,
    /// The page's buttons and links, to answer with `logins.answer`.
    #[serde(default)]
    pub choices: Vec<String>,
    /// The site did not take the last code.
    #[serde(default)]
    pub code_refused: bool,
    /// The window is minimized.
    #[serde(default)]
    pub hidden: bool,
}

/// `logins.answer`: what the user says to the page an automatic sign-in waits at: exactly one of
/// a verification code, one of its `choices`, or `show_window` to go on in the window.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginsAnswerPayload {
    /// Held in memory until it is filled in; never stored or logged.
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub choice: Option<String>,
    #[serde(default)]
    pub show_window: bool,
}

impl std::fmt::Debug for LoginsAnswerPayload {
    /// Never shows the code.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginsAnswerPayload")
            .field("code", &self.code.as_ref().map(|_| "***"))
            .field("choice", &self.choice)
            .field("show_window", &self.show_window)
            .finish()
    }
}

/// The answer to every `logins.*` request. Never holds a password or a cookie.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginsListResultPayload {
    /// A Chromium that can show the sign-in window was found.
    pub available: bool,
    pub logins: Vec<SiteLogin>,
    pub window: Option<LoginWindowPayload>,
    /// Why a sign-in window just closed without keeping a session.
    pub note: Option<String>,
}
