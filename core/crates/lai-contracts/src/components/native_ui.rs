//! Native UI (SwiftUI menu bar app) boundary, as seen from the core.
//!
//! The UI talks to the core only through the IPC protocol in [`crate::ipc`]. Core-initiated
//! interactions (permission prompts, notifications) go through this channel abstraction.

use async_trait::async_trait;
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::base::Timestamp;
use crate::components::permissions::{PermissionDecision, PermissionRequest};
use crate::errors::LaiResult;
use crate::ipc::ServerEnvelope;

crate::str_enum! {
    pub enum NotificationLevel {
        Info = "info",
        Warning = "warning",
        Error = "error",
    }
}

impl Default for NotificationLevel {
    fn default() -> Self {
        NotificationLevel::Info
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UINotification {
    pub id: Uuid,
    pub level: NotificationLevel,
    /// 1..=256 characters.
    pub title: String,
    /// At most 4096 characters.
    pub body: String,
}

#[async_trait]
pub trait NativeUIChannel: Send + Sync {
    async fn notify(&self, notification: UINotification) -> LaiResult<()>;
    /// Ask the user; returns a denial if the UI is not connected.
    async fn prompt_permission(&self, request: PermissionRequest) -> LaiResult<PermissionDecision>;
    fn is_connected(&self) -> bool;
}

// ============================================================================ push channel (Phase 4)

/// How long an unacknowledged notification stays deliverable (an app that reconnects within this
/// window receives what it missed).
pub const NOTIFICATION_TTL_SECONDS: i64 = 600;

crate::str_enum! {
    pub enum UINotificationKind {
        ApprovalRequired = "approval_required",
        ApprovalResolved = "approval_resolved",
        TaskUpdate = "task_update",
        Browser = "browser",
        System = "system",
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewUINotification {
    pub kind: UINotificationKind,
    #[serde(default)]
    pub level: NotificationLevel,
    /// 1..=256 characters.
    pub title: String,
    /// At most 4096 characters.
    pub body: String,
    #[serde(default)]
    pub approval_id: Option<Uuid>,
    #[serde(default)]
    pub task_id: Option<Uuid>,
    #[serde(default)]
    pub confirm: bool,
}

impl NewUINotification {
    pub fn new(
        kind: UINotificationKind,
        title: impl Into<String>,
        body: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            level: NotificationLevel::Info,
            title: title.into(),
            body: body.into(),
            approval_id: None,
            task_id: None,
            confirm: false,
        }
    }
}

/// One notification from the core's outbox. `seq` orders them and is what `ui.ack` takes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UIPushNotification {
    /// At least 1.
    pub seq: i64,
    pub id: Uuid,
    pub kind: UINotificationKind,
    pub level: NotificationLevel,
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub approval_id: Option<Uuid>,
    #[serde(default)]
    pub task_id: Option<Uuid>,
    /// The approval needs explicit confirmation (one-time, cannot be undone / sensitive).
    #[serde(default)]
    pub confirm: bool,
    pub created_at: Timestamp,
    pub expires_at: Timestamp,
    /// The `ui.show_notifications` setting when this was sent: post a macOS notification.
    pub show_system_notification: bool,
}

#[async_trait]
pub trait NotificationOutbox: Send + Sync {
    async fn add(
        &self,
        notification: NewUINotification,
        now: Timestamp,
        ttl_seconds: i64,
    ) -> LaiResult<UIPushNotification>;
    async fn pending(
        &self,
        after_seq: i64,
        now: Timestamp,
        limit: i64,
    ) -> LaiResult<Vec<UIPushNotification>>;
    async fn mark_delivered(&self, seqs: Vec<i64>, now: Timestamp) -> LaiResult<()>;
    async fn ack(&self, seqs: Vec<i64>, now: Timestamp) -> LaiResult<i64>;
    async fn ack_for_approval(&self, approval_id: Uuid, now: Timestamp) -> LaiResult<Vec<i64>>;
    async fn purge(&self, now: Timestamp) -> LaiResult<i64>;
    async fn last_seq(&self) -> LaiResult<i64>;
}

/// Called with the id of a connection that closed.
pub type DisconnectListener = Box<dyn Fn(Uuid) -> BoxFuture<'static, ()> + Send + Sync>;

/// The IPC transport, as the notification service sees it.
#[async_trait]
pub trait UIConnections: Send + Sync {
    /// Send an event to one authenticated connection; `false` if it is gone.
    async fn send_to(&self, connection_id: Uuid, event: ServerEnvelope) -> bool;
    fn add_disconnect_listener(&self, listener: DisconnectListener);
}
