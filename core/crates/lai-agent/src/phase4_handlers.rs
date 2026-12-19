//! IPC handlers for the Browser Manager and the native UI push channel (Phase 4).

use std::sync::Arc;

use lai_application::dispatcher::RequestRouter;
use lai_application::expect_payload;
use lai_application::notifications::NotificationService;
use lai_contracts::dispatch::RequestContext;
use lai_contracts::errors::LaiResult;
use lai_contracts::ipc::{ClientEnvelope, ClientMessage, ServerEnvelope, ServerMessage};
use lai_contracts::ipc_payloads::{
    BrowserSessionClosedPayload, BrowserSessionsResultPayload, UIAckedPayload, UISubscribedPayload,
};

use crate::browser::BrowserManager;
use crate::handler_util::register_plain;

pub struct Phase4Handlers {
    browser: BrowserManager,
    notifications: Arc<NotificationService>,
}

impl Phase4Handlers {
    pub fn new(browser: BrowserManager, notifications: Arc<NotificationService>) -> Self {
        Self {
            browser,
            notifications,
        }
    }

    /// Register this module's handlers on `router`, skipping types that already have one.
    pub fn register(self: &Arc<Self>, router: &RequestRouter) -> LaiResult<()> {
        register_plain!(router, self, {
            "browser.sessions" => browser_sessions,
            "browser.close_session" => browser_close_session,
            "ui.subscribe" => ui_subscribe,
            "ui.ack" => ui_ack,
        });
        Ok(())
    }

    pub async fn browser_sessions(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        expect_payload!(request, ClientMessage::BrowserSessions)?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::BrowserSessionsResult(BrowserSessionsResultPayload {
                status: self.browser.status(),
            }),
        ))
    }

    pub async fn browser_close_session(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::BrowserCloseSession)?;
        let session_id = p.session_id;
        let closed = self
            .browser
            .close_session(session_id, "closed by user", &ctx.client_name)
            .await;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::BrowserSessionClosed(BrowserSessionClosedPayload { session_id, closed }),
        ))
    }

    pub async fn ui_subscribe(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::UISubscribe)?;
        let (last_seq, notifications, grace) =
            self.notifications.subscribe(ctx, p.after_seq).await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::UISubscribed(UISubscribedPayload {
                last_seq,
                notifications,
                disconnect_grace_seconds: grace,
            }),
        ))
    }

    pub async fn ui_ack(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::UIAck)?;
        let acked = self.notifications.ack(&p.seqs).await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::UIAcked(UIAckedPayload { acked }),
        ))
    }
}
