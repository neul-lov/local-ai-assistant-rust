//! Versioned IPC wire protocol (v1) between the native UI and the Agent Core.
//!
//! Transport: Unix domain stream socket. Each message is one frame: `uint32 big-endian length`
//! followed by `length` bytes of UTF-8 JSON.
//!
//! Every message is an *envelope*:
//!
//! ```text
//! {
//!   "protocol_version": 1,
//!   "type": "system.ping",
//!   "request_id": "<uuid>",
//!   "timestamp": "<RFC 3339 / ISO 8601 with timezone>",
//!   "timeout_ms": 5000,          # requests only, optional
//!   "payload": { ... }           # type-specific, closed schema
//! }
//! ```
//!
//! Responses echo the `request_id` of the request they answer. Errors are `type == "error"`
//! envelopes; when the offending request id cannot be determined, [`NIL_REQUEST_ID`] is used.
//!
//! The Rust shape: [`ClientMessage`] / [`ServerMessage`] are adjacently tagged enums
//! (`{"type": .., "payload": ..}`); [`Envelope`] wraps one with the header fields and flattens it
//! on the wire. [`ClientEnvelope`] carries `timeout_ms` (always serialized, `null` when unset);
//! [`ServerEnvelope`] never has it.

use std::fmt;
use std::marker::PhantomData;

use serde::de::{self, DeserializeOwned, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

use crate::base::{utc_now, JsonMap, JsonValue, Timestamp};
use crate::components::scheduler::{TaskSpec, TaskUpdate};
use crate::errors::{ErrorCode, LaiError};
use crate::ipc_payloads::*;
use crate::lifecycle::{ComponentHealth, OverallHealth};

pub const PROTOCOL_VERSION: i64 = 1;
pub const SUPPORTED_PROTOCOL_VERSIONS: &[i64] = &[PROTOCOL_VERSION];
/// Hard upper bound accepted by the schema; the server may enforce a lower one.
pub const MAX_TIMEOUT_MS: i64 = 600_000;
/// Used as `request_id` of error responses for unidentifiable requests.
pub const NIL_REQUEST_ID: Uuid = Uuid::nil();
/// Frame header size in bytes (uint32 big-endian length prefix).
pub const FRAME_HEADER_BYTES: usize = 4;

pub const TOKEN_PATTERN: &str = r"^[A-Za-z0-9_-]+$";

// --------------------------------------------------------------------------- payloads

/// Payload with no fields (still a closed object).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmptyPayload {}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthHelloPayload {
    /// 32..=256 characters matching [`TOKEN_PATTERN`].
    pub token: String,
    /// 1..=64 characters.
    pub client_name: String,
    /// 1..=64 characters.
    pub client_version: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthOkPayload {
    pub session_id: Uuid,
    pub server_version: String,
    pub protocol_version: i64,
    pub max_frame_bytes: i64,
    pub default_timeout_ms: i64,
    pub max_timeout_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PingPayload {
    /// At most 128 characters.
    #[serde(default)]
    pub nonce: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PongPayload {
    pub nonce: Option<String>,
    pub server_time: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthReportPayload {
    pub status: OverallHealth,
    pub uptime_seconds: f64,
    pub server_version: String,
    pub components: Vec<ComponentHealth>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelPayload {
    pub target_request_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelAckPayload {
    pub target_request_id: Uuid,
    pub cancelled: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupResultPayload {
    pub backup_file: String,
    pub size_bytes: i64,
    pub created_at: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorPayload {
    pub code: ErrorCode,
    pub message: String,
    pub retryable: bool,
    #[serde(default)]
    pub details: JsonMap,
}

// --------------------------------------------------------------------------- messages

macro_rules! message_enum {
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            $( $(#[$vmeta:meta])* $variant:ident($payload:ty) = $tag:literal, )*
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
        #[serde(tag = "type", content = "payload", deny_unknown_fields)]
        pub enum $name {
            $( $(#[$vmeta])* #[serde(rename = $tag)] $variant($payload), )*
        }

        impl $name {
            /// Every `type` value of this direction, in declaration order.
            pub const TYPES: &'static [&'static str] = &[$($tag),*];

            /// The wire `type` of this message.
            pub fn message_type(&self) -> &'static str {
                match self {
                    $( Self::$variant(_) => $tag, )*
                }
            }
        }
    };
}

message_enum! {
    /// Every message a client sends (Python `ClientMessage`).
    pub enum ClientMessage {
        AuthHello(AuthHelloPayload) = "auth.hello",
        Cancel(CancelPayload) = "request.cancel",
        Ping(PingPayload) = "system.ping",
        Health(EmptyPayload) = "system.health",
        Backup(EmptyPayload) = "storage.backup",
        // Phase 2
        ModelList(ModelListPayload) = "model.list",
        ModelEstimate(ModelRefPayload) = "model.estimate",
        ModelLoad(ModelRefPayload) = "model.load",
        ModelUnload(EmptyPayload) = "model.unload",
        ModelSwitch(ModelRefPayload) = "model.switch",
        ModelStatus(EmptyPayload) = "model.get_status",
        ModelRegisterCustom(ModelRegisterCustomPayload) = "model.register_custom",
        ModelUnregisterCustom(ModelUnregisterCustomPayload) = "model.unregister_custom",
        ChatSend(ChatSendPayload) = "chat.send",
        ChatHistory(ChatHistoryPayload) = "chat.history",
        ChatNewSession(ChatNewSessionPayload) = "chat.new_session",
        ChatSessions(ChatSessionsPayload) = "chat.sessions",
        ChatRenameSession(ChatRenameSessionPayload) = "chat.rename_session",
        SettingsGet(SettingsGetPayload) = "settings.get",
        SettingsUpdate(SettingsUpdatePayload) = "settings.update",
        TasksList(EmptyPayload) = "tasks.list",
        TaskCancel(TaskCancelPayload) = "tasks.cancel",
        ApprovalsList(EmptyPayload) = "approvals.list",
        ApprovalDecide(ApprovalDecidePayload) = "approvals.decide",
        PermissionsList(EmptyPayload) = "permissions.list",
        PermissionRevoke(PermissionRevokePayload) = "permissions.revoke",
        ResourcesSnapshot(EmptyPayload) = "resources.snapshot",
        DashboardSnapshot(EmptyPayload) = "dashboard.snapshot",
        MemoryStats(EmptyPayload) = "memory.stats",
        MemoryClear(EmptyPayload) = "memory.clear",
        Power(PowerPayload) = "system.power",
        // Phase 3: agent core, long-term memory, context lifecycle
        AgentRun(AgentRunPayload) = "agent.run",
        AgentResume(AgentTaskRefPayload) = "agent.resume",
        AgentCancel(AgentTaskRefPayload) = "agent.cancel",
        AgentList(AgentListPayload) = "agent.list",
        AgentGet(AgentTaskRefPayload) = "agent.get",
        MemoryRemember(MemoryRememberPayload) = "memory.remember",
        MemorySearch(MemorySearchPayload) = "memory.search",
        MemoryGet(MemoryRefPayload) = "memory.get",
        MemoryUpdate(MemoryUpdatePayload) = "memory.update",
        MemoryVerify(MemoryRefPayload) = "memory.verify",
        MemoryRetract(MemoryRetractPayload) = "memory.retract",
        MemoryDelete(MemoryDeletePayload) = "memory.delete",
        MemoryExport(MemoryExportPayload) = "memory.export",
        ContextStatus(ContextRefPayload) = "context.status",
        ContextConsolidate(ContextRefPayload) = "context.consolidate",
        // Phase 4: browser and UI push channel
        /// The browser's sessions, worker and memory (measured apart from the model memory budget).
        BrowserSessions(EmptyPayload) = "browser.sessions",
        BrowserCloseSession(BrowserCloseSessionPayload) = "browser.close_session",
        /// Make this connection the app's push channel: notifications arrive as `ui.notification`
        /// events (request id = this request's id) until the connection closes.
        UISubscribe(UISubscribePayload) = "ui.subscribe",
        UIAck(UIAckPayload) = "ui.ack",
        // Phase 5: Screen Engine
        /// The Screen Engine's state; starts the helper (for its permissions) only while capture is on.
        ScreenStatus(EmptyPayload) = "screen.status",
        /// One capture attempt now (needs `screen.capture_enabled`).
        ScreenCaptureNow(EmptyPayload) = "screen.capture_now",
        ScreenClearHistory(EmptyPayload) = "screen.clear_history",
        /// Ask macOS for a permission the helper needs (needs `screen.capture_enabled`).
        ScreenRequestPermission(ScreenRequestPermissionPayload) = "screen.request_permission",
        // Phase 6: Account Hub
        AccountsList(EmptyPayload) = "accounts.list",
        /// Start an OAuth 2.0 PKCE link: a 127.0.0.1 loopback listener and the consent URL.
        AccountsBeginLink(AccountsBeginLinkPayload) = "accounts.begin_link",
        /// Wait for the browser redirect, exchange the code, keep the refresh token in the Keychain.
        AccountsCompleteLink(AccountsCompleteLinkPayload) = "accounts.complete_link",
        AccountsUnlink(AccountRefPayload) = "accounts.unlink",
        AccountsRefresh(AccountRefPayload) = "accounts.refresh",
        // Phase 7: Task Scheduler
        SchedulerList(EmptyPayload) = "scheduler.list",
        /// Create a task from a TaskSpec (kind and arguments are validated by the scheduler).
        SchedulerCreate(TaskSpec) = "scheduler.create",
        /// Change some fields: name, trigger, arguments, priority, pause/resume, expiry, retry.
        SchedulerUpdate(TaskUpdate) = "scheduler.update",
        SchedulerCancel(SchedulerTaskRefPayload) = "scheduler.cancel",
        /// Execution slots, newest first (`task_id` omitted: every task).
        SchedulerRuns(SchedulerRunsPayload) = "scheduler.runs",
        // Phase 7: Computer Control (allowlisted macOS automation)
        AutomationStatus(EmptyPayload) = "automation.status",
        AutomationAdapters(EmptyPayload) = "automation.adapters",
        /// Ask macOS for a permission: `accessibility` or a bundle id (e.g. `com.apple.Notes`).
        AutomationRequestPermission(AutomationRequestPermissionPayload) = "automation.request_permission",
        // Phase 8.5: Korean embeddings and hybrid retrieval
        /// The embedding worker, model, vector coverage and the latest reindex job.
        MemoryEmbeddingsStatus(EmptyPayload) = "memory.embeddings_status",
        /// Start (`force`: re-embed everything) or cancel the batch reindex.
        MemoryReindexEmbeddings(MemoryReindexEmbeddingsPayload) = "memory.reindex_embeddings",
        // Tools in chat: web search provider and its API key (kept in the Keychain)
        /// Whether web search is on, which provider answers, whether a Brave key is saved.
        WebStatus(EmptyPayload) = "web.status",
        /// Save (or with `key` null remove) the Brave Search API key in the Keychain.
        WebSetKey(WebSetKeyPayload) = "web.set_key",
        // Hybrid model routing: cloud first, private requests on this Mac
        /// Routing mode, the model answering now, the cloud provider's state and both local slots.
        RoutingStatus(EmptyPayload) = "routing.status",
        /// Save (or with `key` null remove) a cloud provider's API key in the Keychain.
        RoutingSetKey(RoutingSetKeyPayload) = "routing.set_key",
        /// A chat window opened (warm the tiny model up) or closed (free it).
        ChatPresence(ChatPresencePayload) = "chat.presence",
        /// Keep a conversation on this Mac from now on.
        ChatSetLocalOnly(ChatSessionRefPayload) = "chat.set_local_only",
        // Website sign-ins (password and session only in the Keychain)
        LoginsList(EmptyPayload) = "logins.list",
        /// Add or change a website sign-in; the password goes to the Keychain only.
        LoginsSave(LoginsSavePayload) = "logins.save",
        LoginsDelete(LoginRefPayload) = "logins.delete",
        /// Sign in with the saved user name and password in a minimized window (without a saved
        /// password: open the window for the user).
        LoginsSignIn(LoginRefPayload) = "logins.sign_in",
        /// A verification code or a choice for the page the sign-in waits at, or show its window.
        LoginsAnswer(LoginsAnswerPayload) = "logins.answer",
        /// Keep the window's session in the Keychain, or cancel.
        LoginsFinish(LoginsFinishPayload) = "logins.finish",
        /// Forget the saved session (the password stays).
        LoginsSignOut(LoginRefPayload) = "logins.sign_out",
    }
}

impl ClientMessage {
    /// Requests that are routed to the dispatcher (everything except handshake / cancel);
    /// Python's `DispatchableRequest` union.
    pub fn is_dispatchable(&self) -> bool {
        !matches!(self, Self::AuthHello(_) | Self::Cancel(_))
    }
}

message_enum! {
    /// Every message the server sends (Python `ServerMessage`). `chat.delta`, `agent.step`,
    /// `agent.task` and `ui.notification` are *events* (see [`EVENT_TYPES`]); everything else is a
    /// terminal response.
    pub enum ServerMessage {
        AuthOk(AuthOkPayload) = "auth.ok",
        Pong(PongPayload) = "system.pong",
        HealthReport(HealthReportPayload) = "system.health_report",
        CancelAck(CancelAckPayload) = "request.cancel_ack",
        BackupResult(BackupResultPayload) = "storage.backup_result",
        Error(ErrorPayload) = "error",
        // Phase 2
        ModelListResult(ModelListResultPayload) = "model.list_result",
        ModelEstimateResult(ModelEstimateResultPayload) = "model.estimate_result",
        ModelStatus(ModelStatusPayload) = "model.status",
        ModelRegistered(ModelRegisteredPayload) = "model.registered",
        ModelUnregistered(RemovedPayload) = "model.unregistered",
        /// Streaming event: zero or more are sent with the request id of a `chat.send` before its
        /// single terminal response (`chat.reply` / `error`).
        ChatDelta(ChatDeltaPayload) = "chat.delta",
        ChatReply(ChatReplyPayload) = "chat.reply",
        ChatHistoryResult(ChatHistoryResultPayload) = "chat.history_result",
        ChatSession(ChatSessionPayload) = "chat.session",
        ChatSessionsResult(ChatSessionsResultPayload) = "chat.sessions_result",
        SettingsValues(SettingsValuesPayload) = "settings.values",
        TasksListResult(TasksListResultPayload) = "tasks.list_result",
        TaskCancelResult(TaskCancelResultPayload) = "tasks.cancel_result",
        ApprovalsListResult(ApprovalsListResultPayload) = "approvals.list_result",
        ApprovalDecided(ApprovalDecidedPayload) = "approvals.decided",
        PermissionsListResult(PermissionsListResultPayload) = "permissions.list_result",
        PermissionRevoked(RemovedPayload) = "permissions.revoked",
        ResourcesSnapshotResult(ResourcesSnapshotPayload) = "resources.snapshot_result",
        DashboardSnapshotResult(DashboardSnapshotPayload) = "dashboard.snapshot_result",
        MemoryStatsResult(MemoryStatsPayload) = "memory.stats_result",
        MemoryCleared(MemoryClearedPayload) = "memory.cleared",
        PowerAck(PowerAckPayload) = "system.power_ack",
        // Phase 3
        AgentStep(AgentStepEventPayload) = "agent.step",
        /// The task's record changed (running, waiting for approval, finished). Like `agent.step`
        /// it is sent to every connected client, also after the starting request was answered.
        AgentTask(AgentResultPayload) = "agent.task",
        AgentStarted(AgentStartedPayload) = "agent.started",
        AgentResult(AgentResultPayload) = "agent.result",
        AgentListResult(AgentListResultPayload) = "agent.list_result",
        AgentDetail(AgentDetailPayload) = "agent.detail",
        MemoryWriteResult(MemoryWriteResultPayload) = "memory.write_result",
        MemorySearchResult(MemorySearchResultPayload) = "memory.search_result",
        MemoryDetail(MemoryDetailPayload) = "memory.detail",
        MemoryErased(MemoryErasedPayload) = "memory.erased",
        MemoryExported(MemoryExportedPayload) = "memory.exported",
        ContextStatusResult(ContextStatusResultPayload) = "context.status_result",
        ContextConsolidated(ContextConsolidatedPayload) = "context.consolidated",
        // Phase 4
        BrowserSessionsResult(BrowserSessionsResultPayload) = "browser.sessions_result",
        BrowserSessionClosed(BrowserSessionClosedPayload) = "browser.session_closed",
        UISubscribed(UISubscribedPayload) = "ui.subscribed",
        UIAcked(UIAckedPayload) = "ui.acked",
        /// A notification pushed by the core to a subscribed app (acknowledge it with `ui.ack`).
        UINotification(UINotificationPayload) = "ui.notification",
        // Phase 5
        ScreenStatusResult(ScreenStatusResultPayload) = "screen.status_result",
        ScreenCaptured(ScreenCapturedPayload) = "screen.captured",
        ScreenHistoryCleared(ScreenHistoryClearedPayload) = "screen.history_cleared",
        ScreenPermissionResult(ScreenPermissionResultPayload) = "screen.permission_result",
        // Phase 6
        AccountsListResult(AccountsListResultPayload) = "accounts.list_result",
        AccountsLinkStarted(AccountsLinkStartedPayload) = "accounts.link_started",
        AccountsLinked(AccountInfoPayload) = "accounts.linked",
        AccountsUnlinked(AccountsUnlinkedPayload) = "accounts.unlinked",
        AccountsRefreshed(AccountInfoPayload) = "accounts.refreshed",
        // Phase 7
        SchedulerListResult(SchedulerListResultPayload) = "scheduler.list_result",
        /// The task after create, update or cancel.
        SchedulerTask(SchedulerTaskPayload) = "scheduler.task",
        SchedulerRunsResult(SchedulerRunsResultPayload) = "scheduler.runs_result",
        AutomationStatusResult(AutomationStatusResultPayload) = "automation.status_result",
        AutomationAdaptersResult(AutomationAdaptersResultPayload) = "automation.adapters_result",
        AutomationPermissionResult(AutomationPermissionResultPayload) = "automation.permission_result",
        // Phase 8.5
        MemoryEmbeddingsStatusResult(MemoryEmbeddingsStatusPayload) = "memory.embeddings_status_result",
        WebStatusResult(WebStatusPayload) = "web.status_result",
        RoutingStatusResult(RoutingStatusPayload) = "routing.status_result",
        LoginsListResult(LoginsListResultPayload) = "logins.list_result",
    }
}

impl ServerMessage {
    /// True for intermediate events (never terminal responses).
    pub fn is_event(&self) -> bool {
        EVENT_TYPES.contains(&self.message_type())
    }
}

/// Message types that are intermediate events, never terminal responses.
pub const EVENT_TYPES: &[&str] = &["chat.delta", "agent.step", "agent.task", "ui.notification"];

/// Request type -> the response type a successful call produces.
pub const RESPONSE_TYPE_FOR_REQUEST: &[(&str, &str)] = &[
    ("auth.hello", "auth.ok"),
    ("system.ping", "system.pong"),
    ("system.health", "system.health_report"),
    ("request.cancel", "request.cancel_ack"),
    ("storage.backup", "storage.backup_result"),
    ("model.list", "model.list_result"),
    ("model.estimate", "model.estimate_result"),
    ("model.load", "model.status"),
    ("model.unload", "model.status"),
    ("model.switch", "model.status"),
    ("model.get_status", "model.status"),
    ("model.register_custom", "model.registered"),
    ("model.unregister_custom", "model.unregistered"),
    ("chat.send", "chat.reply"),
    ("chat.history", "chat.history_result"),
    ("chat.new_session", "chat.session"),
    ("chat.sessions", "chat.sessions_result"),
    ("chat.rename_session", "chat.session"),
    ("settings.get", "settings.values"),
    ("settings.update", "settings.values"),
    ("tasks.list", "tasks.list_result"),
    ("tasks.cancel", "tasks.cancel_result"),
    ("approvals.list", "approvals.list_result"),
    ("approvals.decide", "approvals.decided"),
    ("permissions.list", "permissions.list_result"),
    ("permissions.revoke", "permissions.revoked"),
    ("resources.snapshot", "resources.snapshot_result"),
    ("dashboard.snapshot", "dashboard.snapshot_result"),
    ("memory.stats", "memory.stats_result"),
    ("memory.clear", "memory.cleared"),
    ("system.power", "system.power_ack"),
    ("agent.run", "agent.started"),
    ("agent.resume", "agent.started"),
    ("agent.cancel", "agent.result"),
    ("agent.list", "agent.list_result"),
    ("agent.get", "agent.detail"),
    ("memory.remember", "memory.write_result"),
    ("memory.search", "memory.search_result"),
    ("memory.get", "memory.detail"),
    ("memory.update", "memory.write_result"),
    ("memory.verify", "memory.write_result"),
    ("memory.retract", "memory.write_result"),
    ("memory.delete", "memory.erased"),
    ("memory.export", "memory.exported"),
    ("context.status", "context.status_result"),
    ("context.consolidate", "context.consolidated"),
    ("browser.sessions", "browser.sessions_result"),
    ("browser.close_session", "browser.session_closed"),
    ("ui.subscribe", "ui.subscribed"),
    ("ui.ack", "ui.acked"),
    ("screen.status", "screen.status_result"),
    ("screen.capture_now", "screen.captured"),
    ("screen.clear_history", "screen.history_cleared"),
    ("screen.request_permission", "screen.permission_result"),
    ("accounts.list", "accounts.list_result"),
    ("accounts.begin_link", "accounts.link_started"),
    ("accounts.complete_link", "accounts.linked"),
    ("accounts.unlink", "accounts.unlinked"),
    ("accounts.refresh", "accounts.refreshed"),
    ("scheduler.list", "scheduler.list_result"),
    ("scheduler.create", "scheduler.task"),
    ("scheduler.update", "scheduler.task"),
    ("scheduler.cancel", "scheduler.task"),
    ("scheduler.runs", "scheduler.runs_result"),
    ("automation.status", "automation.status_result"),
    ("automation.adapters", "automation.adapters_result"),
    (
        "automation.request_permission",
        "automation.permission_result",
    ),
    (
        "memory.embeddings_status",
        "memory.embeddings_status_result",
    ),
    (
        "memory.reindex_embeddings",
        "memory.embeddings_status_result",
    ),
    ("web.status", "web.status_result"),
    ("web.set_key", "web.status_result"),
    ("routing.status", "routing.status_result"),
    ("routing.set_key", "routing.status_result"),
    ("chat.presence", "routing.status_result"),
    ("chat.set_local_only", "chat.session"),
    ("logins.list", "logins.list_result"),
    ("logins.save", "logins.list_result"),
    ("logins.delete", "logins.list_result"),
    ("logins.sign_in", "logins.list_result"),
    ("logins.answer", "logins.list_result"),
    ("logins.finish", "logins.list_result"),
    ("logins.sign_out", "logins.list_result"),
];

/// Look up [`RESPONSE_TYPE_FOR_REQUEST`].
pub fn response_type_for_request(request_type: &str) -> Option<&'static str> {
    RESPONSE_TYPE_FOR_REQUEST
        .iter()
        .find(|(request, _)| *request == request_type)
        .map(|(_, response)| *response)
}

// --------------------------------------------------------------------------- envelopes

/// A message direction usable inside an [`Envelope`].
pub trait MessageBody: Serialize + DeserializeOwned {
    /// Requests carry `timeout_ms`; responses and events never do.
    const CARRIES_TIMEOUT: bool;
    /// Responses default `protocol_version` and `timestamp` when absent (Python `_Response`).
    const HEADER_DEFAULTS: bool;
    fn message_type(&self) -> &'static str;
}

impl MessageBody for ClientMessage {
    const CARRIES_TIMEOUT: bool = true;
    const HEADER_DEFAULTS: bool = false;
    fn message_type(&self) -> &'static str {
        ClientMessage::message_type(self)
    }
}

impl MessageBody for ServerMessage {
    const CARRIES_TIMEOUT: bool = false;
    const HEADER_DEFAULTS: bool = true;
    fn message_type(&self) -> &'static str {
        ServerMessage::message_type(self)
    }
}

/// One frame's JSON: header fields plus the flattened `type` / `payload` of `message`.
/// `protocol_version` is not stored: it is always [`PROTOCOL_VERSION`] on the wire.
#[derive(Clone, Debug, PartialEq)]
pub struct Envelope<M> {
    pub request_id: Uuid,
    pub timestamp: Timestamp,
    /// Requests only (1..=[`MAX_TIMEOUT_MS`]); always `None` for server messages.
    pub timeout_ms: Option<i64>,
    pub message: M,
}

pub type ClientEnvelope = Envelope<ClientMessage>;
pub type ServerEnvelope = Envelope<ServerMessage>;

impl<M: MessageBody> Envelope<M> {
    pub fn message_type(&self) -> &'static str {
        self.message.message_type()
    }

    pub fn protocol_version(&self) -> i64 {
        PROTOCOL_VERSION
    }

    pub fn to_value(&self) -> serde_json::Result<JsonValue> {
        serde_json::to_value(self)
    }

    pub fn from_value(value: JsonValue) -> serde_json::Result<Self> {
        serde_json::from_value(value)
    }

    pub fn to_json(&self) -> serde_json::Result<String> {
        serde_json::to_string(self)
    }

    pub fn from_json(text: &str) -> serde_json::Result<Self> {
        serde_json::from_str(text)
    }
}

impl ClientEnvelope {
    /// A new request with a fresh request id and the current time.
    pub fn request(message: ClientMessage, timeout_ms: Option<i64>) -> Self {
        Self {
            request_id: Uuid::new_v4(),
            timestamp: new_request_timestamp(),
            timeout_ms,
            message,
        }
    }

    pub fn is_dispatchable(&self) -> bool {
        self.message.is_dispatchable()
    }
}

impl ServerEnvelope {
    /// A response or event for `request_id`, stamped now.
    pub fn response(request_id: Uuid, message: ServerMessage) -> Self {
        Self {
            request_id,
            timestamp: utc_now(),
            timeout_ms: None,
            message,
        }
    }

    pub fn is_event(&self) -> bool {
        self.message.is_event()
    }
}

impl<M: MessageBody> Serialize for Envelope<M> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let body = serde_json::to_value(&self.message).map_err(serde::ser::Error::custom)?;
        let JsonValue::Object(mut body) = body else {
            return Err(serde::ser::Error::custom(
                "message did not serialize to an object",
            ));
        };
        let len = if M::CARRIES_TIMEOUT { 6 } else { 5 };
        let mut map = serializer.serialize_map(Some(len))?;
        map.serialize_entry("protocol_version", &PROTOCOL_VERSION)?;
        map.serialize_entry("request_id", &self.request_id)?;
        map.serialize_entry("timestamp", &self.timestamp)?;
        if M::CARRIES_TIMEOUT {
            map.serialize_entry("timeout_ms", &self.timeout_ms)?;
        }
        map.serialize_entry("type", &body.remove("type").unwrap_or(JsonValue::Null))?;
        map.serialize_entry(
            "payload",
            &body.remove("payload").unwrap_or(JsonValue::Null),
        )?;
        map.end()
    }
}

impl<'de, M: MessageBody> Deserialize<'de> for Envelope<M> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EnvelopeVisitor<M>(PhantomData<M>);

        impl<'de, M: MessageBody> Visitor<'de> for EnvelopeVisitor<M> {
            type Value = Envelope<M>;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an IPC envelope object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
                let mut protocol_version: Option<JsonValue> = None;
                let mut request_id: Option<Uuid> = None;
                let mut timestamp: Option<Timestamp> = None;
                let mut timeout_ms: Option<Option<JsonValue>> = None;
                let mut message_type: Option<JsonValue> = None;
                let mut payload: Option<JsonValue> = None;

                while let Some(key) = access.next_key::<String>()? {
                    let duplicate = match key.as_str() {
                        "protocol_version" => {
                            protocol_version.replace(access.next_value()?).is_some()
                        }
                        "request_id" => request_id.replace(access.next_value()?).is_some(),
                        "timestamp" => timestamp.replace(access.next_value()?).is_some(),
                        "timeout_ms" if M::CARRIES_TIMEOUT => {
                            timeout_ms.replace(access.next_value()?).is_some()
                        }
                        "type" => message_type.replace(access.next_value()?).is_some(),
                        "payload" => payload.replace(access.next_value()?).is_some(),
                        other => {
                            return Err(de::Error::custom(format!("unknown field `{other}`")));
                        }
                    };
                    if duplicate {
                        return Err(de::Error::custom(format!("duplicate field `{key}`")));
                    }
                }

                match protocol_version {
                    Some(JsonValue::Number(n)) if n.as_i64() == Some(PROTOCOL_VERSION) => {}
                    None if M::HEADER_DEFAULTS => {}
                    None => return Err(de::Error::missing_field("protocol_version")),
                    Some(other) => {
                        return Err(de::Error::custom(format!(
                            "unsupported protocol_version {other}; expected {PROTOCOL_VERSION}"
                        )));
                    }
                }
                let request_id =
                    request_id.ok_or_else(|| de::Error::missing_field("request_id"))?;
                let timestamp = match timestamp {
                    Some(ts) => ts,
                    None if M::HEADER_DEFAULTS => utc_now(),
                    None => return Err(de::Error::missing_field("timestamp")),
                };
                let timeout_ms = match timeout_ms.flatten() {
                    None | Some(JsonValue::Null) => None,
                    Some(JsonValue::Number(n)) => match n.as_i64() {
                        Some(ms) if (1..=MAX_TIMEOUT_MS).contains(&ms) => Some(ms),
                        _ => {
                            return Err(de::Error::custom(format!(
                                "timeout_ms must be an integer in 1..={MAX_TIMEOUT_MS}"
                            )));
                        }
                    },
                    Some(other) => {
                        return Err(de::Error::custom(format!(
                            "timeout_ms must be an integer, got {other}"
                        )));
                    }
                };
                let message_type = message_type.ok_or_else(|| de::Error::missing_field("type"))?;
                let payload = payload.ok_or_else(|| de::Error::missing_field("payload"))?;
                let mut body = JsonMap::new();
                body.insert("type".to_string(), message_type);
                body.insert("payload".to_string(), payload);
                let message = M::deserialize(JsonValue::Object(body)).map_err(de::Error::custom)?;
                Ok(Envelope {
                    request_id,
                    timestamp,
                    timeout_ms,
                    message,
                })
            }
        }

        deserializer.deserialize_map(EnvelopeVisitor(PhantomData))
    }
}

// --------------------------------------------------------------------------- helpers

/// Map an error to a structured, wire-safe error payload.
pub fn error_payload_from_error(err: &LaiError) -> ErrorPayload {
    ErrorPayload {
        code: err.code,
        message: err.message.clone(),
        retryable: err.retryable(),
        details: err.details.clone(),
    }
}

/// The payload for any failure that is not a [`LaiError`]: its message never leaks to the client.
pub fn internal_error_payload() -> ErrorPayload {
    ErrorPayload {
        code: ErrorCode::InternalError,
        message: "An internal error occurred".to_string(),
        retryable: false,
        details: JsonMap::new(),
    }
}

pub fn error_response(
    request_id: Option<Uuid>,
    code: ErrorCode,
    message: impl Into<String>,
    details: Option<JsonMap>,
) -> ServerEnvelope {
    let err = LaiError::with_code(code, message).details(details.unwrap_or_default());
    ServerEnvelope::response(
        request_id.unwrap_or(NIL_REQUEST_ID),
        ServerMessage::Error(error_payload_from_error(&err)),
    )
}

/// `request_id` falls back to the error's own request id, then to [`NIL_REQUEST_ID`].
pub fn error_response_from_error(request_id: Option<Uuid>, err: &LaiError) -> ServerEnvelope {
    let rid = request_id.or(err.request_id).unwrap_or(NIL_REQUEST_ID);
    ServerEnvelope::response(rid, ServerMessage::Error(error_payload_from_error(err)))
}

/// Error response for a failure that is not a [`LaiError`].
pub fn internal_error_response(request_id: Option<Uuid>) -> ServerEnvelope {
    ServerEnvelope::response(
        request_id.unwrap_or(NIL_REQUEST_ID),
        ServerMessage::Error(internal_error_payload()),
    )
}

pub fn new_request_timestamp() -> Timestamp {
    utc_now()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_request_type_has_a_response_type() {
        assert_eq!(ClientMessage::TYPES.len(), RESPONSE_TYPE_FOR_REQUEST.len());
        for t in ClientMessage::TYPES {
            let response = response_type_for_request(t).expect(t);
            assert!(ServerMessage::TYPES.contains(&response), "{response}");
        }
        for t in EVENT_TYPES {
            assert!(ServerMessage::TYPES.contains(t));
        }
        assert_eq!(ServerMessage::TYPES.len(), 65);
        assert_eq!(ClientMessage::TYPES.len(), 82);
    }

    #[test]
    fn request_round_trip_keeps_null_timeout() {
        let raw = json!({
            "protocol_version": 1,
            "request_id": "6f1c1a52-6c39-4b0e-8a39-4c5f7a0e9d11",
            "timestamp": "2026-01-01T00:00:00Z",
            "timeout_ms": null,
            "type": "system.ping",
            "payload": {"nonce": null}
        });
        let env: ClientEnvelope = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(
            env.message,
            ClientMessage::Ping(PingPayload { nonce: None })
        );
        assert!(env.is_dispatchable());
        assert_eq!(serde_json::to_value(&env).unwrap(), raw);
    }

    #[test]
    fn request_rejects_bad_headers() {
        let base = json!({
            "protocol_version": 1,
            "request_id": "6f1c1a52-6c39-4b0e-8a39-4c5f7a0e9d11",
            "timestamp": "2026-01-01T00:00:00Z",
            "type": "system.health",
            "payload": {}
        });
        assert!(serde_json::from_value::<ClientEnvelope>(base.clone()).is_ok());
        for (key, value) in [
            ("protocol_version", json!(2)),
            ("timeout_ms", json!(0)),
            ("timeout_ms", json!(MAX_TIMEOUT_MS + 1)),
            ("extra", json!(1)),
            ("type", json!("system.nope")),
            ("payload", json!({"x": 1})),
        ] {
            let mut bad = base.clone();
            bad[key] = value;
            assert!(
                serde_json::from_value::<ClientEnvelope>(bad).is_err(),
                "{key}"
            );
        }
        let mut missing = base.clone();
        missing.as_object_mut().unwrap().remove("timestamp");
        assert!(serde_json::from_value::<ClientEnvelope>(missing).is_err());
    }

    #[test]
    fn server_envelope_has_no_timeout_and_defaults_header() {
        let env = error_response(None, ErrorCode::NotFound, "nope", None);
        let value = serde_json::to_value(&env).unwrap();
        assert_eq!(value["request_id"], json!(NIL_REQUEST_ID.to_string()));
        assert!(value.get("timeout_ms").is_none());
        assert_eq!(value["type"], json!("error"));
        assert_eq!(value["payload"]["code"], json!("NOT_FOUND"));
        assert_eq!(value["payload"]["details"], json!({}));

        let mut with_timeout = value.clone();
        with_timeout["timeout_ms"] = json!(5);
        assert!(serde_json::from_value::<ServerEnvelope>(with_timeout).is_err());

        let mut bare = value.clone();
        bare.as_object_mut().unwrap().remove("protocol_version");
        bare.as_object_mut().unwrap().remove("timestamp");
        assert!(serde_json::from_value::<ServerEnvelope>(bare).is_ok());
    }

    #[test]
    fn error_response_from_error_prefers_explicit_then_error_request_id() {
        let rid = Uuid::new_v4();
        let err = LaiError::not_found("gone").request_id(rid);
        assert_eq!(error_response_from_error(None, &err).request_id, rid);
        let other = Uuid::new_v4();
        assert_eq!(
            error_response_from_error(Some(other), &err).request_id,
            other
        );
        let plain = LaiError::internal("boom");
        assert_eq!(
            error_response_from_error(None, &plain).request_id,
            NIL_REQUEST_ID
        );
        let payload = internal_error_payload();
        assert_eq!(payload.message, "An internal error occurred");
        assert!(!payload.retryable);
    }

    #[test]
    fn events_are_flagged() {
        let event = ServerMessage::ChatDelta(ChatDeltaPayload {
            session_id: Uuid::nil(),
            index: 0,
            text: "hi".into(),
        });
        assert!(event.is_event());
        assert!(!ServerMessage::MemoryCleared(MemoryClearedPayload {
            sessions_deleted: 0,
            messages_deleted: 0
        })
        .is_event());
    }
}
