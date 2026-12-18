//! Handlers for the core's built-in system and storage requests.

use std::sync::Arc;

use lai_contracts::audit::{AuditEvent, AuditOutcome, AuditSink};
use lai_contracts::base::utc_now;
use lai_contracts::dispatch::{HealthProvider, RequestContext};
use lai_contracts::errors::LaiResult;
use lai_contracts::ipc::{
    BackupResultPayload, ClientEnvelope, ClientMessage, HealthReportPayload, PongPayload,
    ServerEnvelope, ServerMessage,
};
use lai_contracts::json_map;
use lai_contracts::lifecycle::OverallHealth;
use lai_contracts::storage::BackupService;

use crate::dispatcher::RequestRouter;
use crate::expect_payload;
use crate::util::python_error_type;

pub struct SystemHandlers {
    health: Arc<dyn HealthProvider>,
    backup: Arc<dyn BackupService>,
    audit: Arc<dyn AuditSink>,
    server_version: String,
}

impl SystemHandlers {
    pub fn new(
        health: Arc<dyn HealthProvider>,
        backup: Arc<dyn BackupService>,
        audit: Arc<dyn AuditSink>,
        server_version: impl Into<String>,
    ) -> Self {
        Self {
            health,
            backup,
            audit,
            server_version: server_version.into(),
        }
    }

    /// Register `system.ping`, `system.health` and `storage.backup` (done in Python's bootstrap).
    pub fn register(self: &Arc<Self>, router: &RequestRouter) -> LaiResult<()> {
        let me = self.clone();
        router.register("system.ping", move |request, ctx| {
            let me = me.clone();
            async move { me.ping(&request, &ctx).await }
        })?;
        let me = self.clone();
        router.register("system.health", move |request, ctx| {
            let me = me.clone();
            async move { me.health(&request, &ctx).await }
        })?;
        let me = self.clone();
        router.register("storage.backup", move |request, ctx| {
            let me = me.clone();
            async move { me.backup(&request, &ctx).await }
        })
    }

    pub async fn ping(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let payload = expect_payload!(request, ClientMessage::Ping)?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::Pong(PongPayload {
                nonce: payload.nonce,
                server_time: utc_now(),
            }),
        ))
    }

    pub async fn health(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let components = self.health.component_health().await;
        let unhealthy = components.iter().filter(|c| !c.healthy).count();
        let status = if unhealthy == 0 {
            OverallHealth::Ok
        } else if unhealthy < components.len() {
            OverallHealth::Degraded
        } else {
            OverallHealth::Failing
        };
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::HealthReport(HealthReportPayload {
                status,
                uptime_seconds: self.health.uptime_seconds(),
                server_version: self.server_version.clone(),
                components,
            }),
        ))
    }

    pub async fn backup(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let info = match self.backup.create_backup().await {
            Ok(info) => info,
            Err(exc) => {
                let mut event =
                    AuditEvent::new("storage.backup", &ctx.client_name, AuditOutcome::Failure)
                        .with_request(Some(request.request_id))
                        .with_details(json_map! {"error_type" => python_error_type(&exc)});
                event.session_id = Some(ctx.session_id);
                self.audit.record(event).await?;
                return Err(exc);
            }
        };
        let path = info.path.display().to_string();
        let size = i64::try_from(info.size_bytes).unwrap_or(i64::MAX);
        let mut event = AuditEvent::new("storage.backup", &ctx.client_name, AuditOutcome::Success)
            .with_request(Some(request.request_id))
            .with_details(json_map! {"path" => path.clone(), "size_bytes" => size});
        event.session_id = Some(ctx.session_id);
        self.audit.record(event).await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::BackupResult(BackupResultPayload {
                backup_file: path,
                size_bytes: size,
                created_at: info.created_at,
            }),
        ))
    }
}
