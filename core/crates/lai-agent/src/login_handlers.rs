//! IPC handlers for website sign-ins (Settings › Accounts). Every operation answers with the list;
//! no answer holds a password or a cookie.

use std::sync::Arc;

use lai_application::dispatcher::RequestRouter;
use lai_application::expect_payload;
use lai_contracts::dispatch::RequestContext;
use lai_contracts::errors::LaiResult;
use lai_contracts::ipc::{ClientEnvelope, ClientMessage, ServerEnvelope, ServerMessage};

use crate::handler_util::register_plain;
use crate::logins::LoginService;

pub struct LoginHandlers {
    logins: LoginService,
}

impl LoginHandlers {
    pub fn new(logins: LoginService) -> Self {
        Self { logins }
    }

    pub fn register(self: &Arc<Self>, router: &RequestRouter) -> LaiResult<()> {
        register_plain!(router, self, {
            "logins.list" => list,
            "logins.save" => save,
            "logins.delete" => delete,
            "logins.sign_in" => sign_in,
            "logins.answer" => answer,
            "logins.finish" => finish,
            "logins.sign_out" => sign_out,
        });
        Ok(())
    }

    async fn respond(
        &self,
        request: &ClientEnvelope,
        done: LaiResult<()>,
    ) -> LaiResult<ServerEnvelope> {
        done.map_err(|e| e.request_id(request.request_id))?;
        let list = self
            .logins
            .list()
            .await
            .map_err(|e| e.request_id(request.request_id))?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::LoginsListResult(list),
        ))
    }

    async fn list(&self, r: &ClientEnvelope, _: &RequestContext) -> LaiResult<ServerEnvelope> {
        expect_payload!(r, ClientMessage::LoginsList)?;
        self.respond(r, Ok(())).await
    }

    async fn save(&self, r: &ClientEnvelope, _: &RequestContext) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(r, ClientMessage::LoginsSave)?;
        let done = self.logins.save(p.clone()).await;
        self.respond(r, done).await
    }

    async fn delete(&self, r: &ClientEnvelope, _: &RequestContext) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(r, ClientMessage::LoginsDelete)?;
        let done = self.logins.delete(p.id).await;
        self.respond(r, done).await
    }

    async fn sign_in(&self, r: &ClientEnvelope, _: &RequestContext) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(r, ClientMessage::LoginsSignIn)?;
        let done = self.logins.sign_in(p.id).await;
        self.respond(r, done).await
    }

    async fn answer(&self, r: &ClientEnvelope, _: &RequestContext) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(r, ClientMessage::LoginsAnswer)?;
        let done = self.logins.answer(p.clone()).await;
        self.respond(r, done).await
    }

    async fn finish(&self, r: &ClientEnvelope, _: &RequestContext) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(r, ClientMessage::LoginsFinish)?;
        let done = self.logins.finish(p.cancel).await;
        self.respond(r, done).await
    }

    async fn sign_out(&self, r: &ClientEnvelope, _: &RequestContext) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(r, ClientMessage::LoginsSignOut)?;
        let done = self.logins.sign_out(p.id).await;
        self.respond(r, done).await
    }
}
