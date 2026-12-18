//! Contracts between the IPC transport (infrastructure) and request handling (application).

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::errors::LaiResult;
use crate::ipc::{ClientEnvelope, ServerEnvelope};
use crate::lifecycle::ComponentHealth;
use crate::security::PeerIdentity;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestContext {
    pub connection_id: Uuid,
    pub session_id: Uuid,
    pub request_id: Uuid,
    pub peer: PeerIdentity,
    pub client_name: String,
    pub timeout_ms: i64,
}

/// Streams intermediate events (e.g. `chat.delta`) for the request being handled.
///
/// Events emitted after the terminal response has been sent are dropped. Both methods take a
/// [`ServerEnvelope`] whose message is one of the event types ([`crate::ipc::EVENT_TYPES`]).
#[async_trait]
pub trait EventSink: Send + Sync {
    async fn emit(&self, event: ServerEnvelope);

    /// Send `event` to every authenticated client connection, independently of this request's
    /// lifetime (for work that outlives the request, e.g. agent tasks). Never fails.
    async fn publish(&self, event: ServerEnvelope);
}

/// Handles an authenticated, validated request and returns its response.
///
/// `request` is always dispatchable ([`ClientEnvelope::is_dispatchable`]). Deadlines and
/// cancellation are enforced by the transport around this call (the handler runs inside a task
/// that may be aborted). An `Err` is turned into an `error` response by the transport.
#[async_trait]
pub trait RequestDispatcher: Send + Sync {
    async fn dispatch(
        &self,
        request: ClientEnvelope,
        ctx: RequestContext,
        events: Arc<dyn EventSink>,
    ) -> LaiResult<ServerEnvelope>;
}

#[async_trait]
pub trait HealthProvider: Send + Sync {
    async fn component_health(&self) -> Vec<ComponentHealth>;

    fn uptime_seconds(&self) -> f64;
}
