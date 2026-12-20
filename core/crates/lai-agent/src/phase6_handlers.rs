//! IPC handlers for the Account Hub (Phase 6). No payload ever carries a token.

use std::sync::Arc;

use lai_application::account_service::AccountService;
use lai_application::dispatcher::RequestRouter;
use lai_application::expect_payload;
use lai_contracts::dispatch::RequestContext;
use lai_contracts::errors::LaiResult;
use lai_contracts::ipc::{ClientEnvelope, ClientMessage, ServerEnvelope, ServerMessage};
use lai_contracts::ipc_payloads::{AccountInfoPayload, AccountsListResultPayload};

use crate::handler_util::register_plain;

/// `accounts.complete_link` waits this much less than the request's own deadline, so its answer
/// (a timeout the app retries) arrives before the request times out.
const COMPLETE_MARGIN_MS: i64 = 1_500;

pub struct Phase6Handlers {
    accounts: AccountService,
}

impl Phase6Handlers {
    pub fn new(accounts: AccountService) -> Self {
        Self { accounts }
    }

    /// Register this module's handlers on `router`, skipping types that already have one.
    pub fn register(self: &Arc<Self>, router: &RequestRouter) -> LaiResult<()> {
        register_plain!(router, self, {
            "accounts.list" => accounts_list,
            "accounts.begin_link" => accounts_begin_link,
            "accounts.complete_link" => accounts_complete_link,
            "accounts.unlink" => accounts_unlink,
            "accounts.refresh" => accounts_refresh,
        });
        Ok(())
    }

    pub async fn accounts_list(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        expect_payload!(request, ClientMessage::AccountsList)?;
        let accounts = self
            .accounts
            .list()
            .await
            .map_err(|e| e.request_id(request.request_id))?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::AccountsListResult(AccountsListResultPayload {
                accounts,
                configured: self.accounts.configured(),
                read_only: self.accounts.read_only(),
            }),
        ))
    }

    pub async fn accounts_begin_link(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::AccountsBeginLink)?;
        let started = self
            .accounts
            .begin_link(p.provider)
            .await
            .map_err(|e| e.request_id(request.request_id))?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::AccountsLinkStarted(started),
        ))
    }

    pub async fn accounts_complete_link(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::AccountsCompleteLink)?;
        let wait = (ctx.timeout_ms - COMPLETE_MARGIN_MS).max(0) as f64 / 1000.0;
        let account = self
            .accounts
            .complete_link(p.link_id, wait)
            .await
            .map_err(|e| e.request_id(request.request_id))?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::AccountsLinked(AccountInfoPayload { account }),
        ))
    }

    pub async fn accounts_unlink(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::AccountsUnlink)?;
        let unlinked = self
            .accounts
            .unlink(p.account_id)
            .await
            .map_err(|e| e.request_id(request.request_id))?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::AccountsUnlinked(unlinked),
        ))
    }

    pub async fn accounts_refresh(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::AccountsRefresh)?;
        let account = self
            .accounts
            .refresh(p.account_id)
            .await
            .map_err(|e| e.request_id(request.request_id))?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::AccountsRefreshed(AccountInfoPayload { account }),
        ))
    }
}
