//! IPC handlers for web search settings: `web.status` and `web.set_key` (Settings › Tools).
//! The API key goes straight to the Keychain and is never returned.

use std::sync::Arc;

use lai_application::dispatcher::RequestRouter;
use lai_application::expect_payload;
use lai_contracts::dispatch::RequestContext;
use lai_contracts::errors::{LaiError, LaiResult};
use lai_contracts::ipc::{ClientEnvelope, ClientMessage, ServerEnvelope, ServerMessage};

use crate::handler_util::register_plain;
use crate::web::WebService;

pub struct WebHandlers {
    web: Arc<WebService>,
}

impl WebHandlers {
    pub fn new(web: Arc<WebService>) -> Self {
        Self { web }
    }

    pub fn register(self: &Arc<Self>, router: &RequestRouter) -> LaiResult<()> {
        register_plain!(router, self, {
            "web.status" => web_status,
            "web.set_key" => web_set_key,
        });
        Ok(())
    }

    async fn respond(&self, request: &ClientEnvelope) -> LaiResult<ServerEnvelope> {
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::WebStatusResult(self.web.status().await),
        ))
    }

    pub async fn web_status(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        expect_payload!(request, ClientMessage::WebStatus)?;
        self.respond(request).await
    }

    pub async fn web_set_key(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::WebSetKey)?;
        if p.provider != "brave" {
            return Err(
                LaiError::validation("only a Brave Search API key can be saved")
                    .request_id(request.request_id),
            );
        }
        self.web
            .set_brave_key(p.key)
            .await
            .map_err(|e| e.request_id(request.request_id))?;
        self.respond(request).await
    }
}
