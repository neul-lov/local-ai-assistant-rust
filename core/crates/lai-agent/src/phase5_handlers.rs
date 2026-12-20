//! IPC handlers for the Screen Engine (Phase 5).

use std::sync::Arc;

use lai_application::dispatcher::RequestRouter;
use lai_application::expect_payload;
use lai_application::screen_service::ScreenService;
use lai_contracts::dispatch::RequestContext;
use lai_contracts::errors::LaiResult;
use lai_contracts::ipc::{ClientEnvelope, ClientMessage, ServerEnvelope, ServerMessage};
use lai_contracts::ipc_payloads::{
    ScreenCapturedPayload, ScreenHistoryClearedPayload, ScreenPermissionResultPayload,
    ScreenStatusResultPayload,
};

use crate::handler_util::register_plain;

pub struct Phase5Handlers {
    screen: ScreenService,
}

impl Phase5Handlers {
    pub fn new(screen: ScreenService) -> Self {
        Self { screen }
    }

    /// Register this module's handlers on `router`, skipping types that already have one.
    pub fn register(self: &Arc<Self>, router: &RequestRouter) -> LaiResult<()> {
        register_plain!(router, self, {
            "screen.status" => screen_status,
            "screen.capture_now" => screen_capture_now,
            "screen.clear_history" => screen_clear_history,
            "screen.request_permission" => screen_request_permission,
        });
        Ok(())
    }

    pub async fn screen_status(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        expect_payload!(request, ClientMessage::ScreenStatus)?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::ScreenStatusResult(ScreenStatusResultPayload {
                status: self.screen.status().await,
            }),
        ))
    }

    pub async fn screen_capture_now(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        expect_payload!(request, ClientMessage::ScreenCaptureNow)?;
        let result = self
            .screen
            .capture("user")
            .await
            .map_err(|e| e.request_id(request.request_id))?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::ScreenCaptured(ScreenCapturedPayload {
                outcome: result.outcome,
                capture: result.capture,
                text: result.text,
                frontmost_app: result.frontmost_app,
            }),
        ))
    }

    pub async fn screen_clear_history(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        expect_payload!(request, ClientMessage::ScreenClearHistory)?;
        let cleared = self.screen.clear_history(&ctx.client_name).await;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::ScreenHistoryCleared(ScreenHistoryClearedPayload { cleared }),
        ))
    }

    pub async fn screen_request_permission(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::ScreenRequestPermission)?;
        let granted = self
            .screen
            .request_permission(p.permission, &ctx.client_name)
            .await
            .map_err(|e| e.request_id(request.request_id))?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::ScreenPermissionResult(ScreenPermissionResultPayload {
                permission: p.permission,
                granted,
                settings_url: p.permission.settings_url().to_string(),
            }),
        ))
    }
}
