//! Permission Manager: the single authority deciding whether a capability may be used.
//!
//! Every privileged action (screen capture, browser automation, mail, calendar, app control, ...)
//! must obtain a `PermissionDecision` first, and every decision is audited.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::base::Timestamp;
use crate::errors::LaiResult;

crate::str_enum! {
    pub enum Capability {
        ScreenCapture = "screen.capture",
        BrowserAutomation = "browser.automation",
        MailRead = "mail.read",
        MailSend = "mail.send",
        CalendarRead = "calendar.read",
        CalendarWrite = "calendar.write",
        AppControl = "app.control",
        FileRead = "file.read",
        FileWrite = "file.write",
        NetworkFetch = "network.fetch",
        ScheduleTask = "scheduler.schedule",
        MemoryWrite = "memory.write",
    }
}

crate::str_enum! {
    pub enum GrantScope {
        Once = "once",
        Session = "session",
        Persistent = "persistent",
    }
}

impl Default for GrantScope {
    fn default() -> Self {
        GrantScope::Once
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionRequest {
    pub capability: Capability,
    /// 1..=128 characters.
    pub requester: String,
    /// 1..=1024 characters.
    pub purpose: String,
    /// At most 2048 characters.
    #[serde(default)]
    pub resource: Option<String>,
    #[serde(default)]
    pub request_id: Option<Uuid>,
    /// The agent task asking, if any, and its goal (the user's own words), shown with the approval.
    #[serde(default)]
    pub task_id: Option<Uuid>,
    /// At most 500 characters.
    #[serde(default)]
    pub goal: Option<String>,
    /// What exactly would happen (e.g. the tool and its validated arguments), neutralized and
    /// bounded; at most 24,000 characters (a full confirmed mail or calendar event).
    #[serde(default)]
    pub preview: Option<String>,
    /// Irreversible action: never covered by an existing grant, only a one-time approval, and the
    /// decision must carry `confirm = true`.
    #[serde(default)]
    pub confirm: bool,
    /// Must be asked fresh even when an existing grant matches: the agent task has read untrusted
    /// content, so an earlier approval (once, for the session or always) does not cover this call.
    #[serde(default)]
    pub fresh: bool,
    /// Upper bound on the wait (e.g. what is left of the IPC request that is waiting), below the
    /// configured approval timeout; in (0, 3600].
    #[serde(default)]
    pub max_wait_seconds: Option<f64>,
}

impl PermissionRequest {
    pub fn new(
        capability: Capability,
        requester: impl Into<String>,
        purpose: impl Into<String>,
    ) -> Self {
        Self {
            capability,
            requester: requester.into(),
            purpose: purpose.into(),
            resource: None,
            request_id: None,
            task_id: None,
            goal: None,
            preview: None,
            confirm: false,
            fresh: false,
            max_wait_seconds: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionDecision {
    pub capability: Capability,
    pub allowed: bool,
    pub scope: Option<GrantScope>,
    pub reason: String,
    pub decided_at: Timestamp,
    #[serde(default)]
    pub expires_at: Option<Timestamp>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionGrant {
    pub id: Uuid,
    pub capability: Capability,
    pub scope: GrantScope,
    pub resource: Option<String>,
    pub requester: String,
    pub granted_at: Timestamp,
    pub expires_at: Option<Timestamp>,
}

#[async_trait]
pub trait PermissionManager: Send + Sync {
    /// Decide without prompting (existing grants / policy only).
    async fn check(&self, request: PermissionRequest) -> LaiResult<PermissionDecision>;
    /// Decide, prompting the user through the Native UI if no grant exists.
    async fn request(&self, request: PermissionRequest) -> LaiResult<PermissionDecision>;
    async fn grant(
        &self,
        capability: Capability,
        scope: GrantScope,
        resource: Option<String>,
    ) -> LaiResult<PermissionGrant>;
    async fn revoke(&self, grant_id: Uuid) -> LaiResult<()>;
    async fn list_grants(&self) -> LaiResult<Vec<PermissionGrant>>;
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalDecisionInput {
    pub approval_id: Uuid,
    pub allow: bool,
    #[serde(default)]
    pub scope: GrantScope,
    #[serde(default)]
    pub confirm: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingApproval {
    pub id: Uuid,
    pub capability: Capability,
    pub requester: String,
    pub purpose: String,
    pub resource: Option<String>,
    pub request_id: Option<Uuid>,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
    #[serde(default)]
    pub task_id: Option<Uuid>,
    #[serde(default)]
    pub goal: Option<String>,
    #[serde(default)]
    pub preview: Option<String>,
    /// Irreversible: allow only once, and only with `confirm = true` in `approvals.decide`.
    #[serde(default)]
    pub confirm: bool,
}

/// Persistent grants (`permission_grants` table). Once / session grants are kept in memory.
#[async_trait]
pub trait PermissionGrantStore: Send + Sync {
    async fn add(&self, grant: PermissionGrant) -> LaiResult<()>;
    async fn remove(&self, grant_id: Uuid) -> LaiResult<bool>;
    async fn list(&self) -> LaiResult<Vec<PermissionGrant>>;
}
