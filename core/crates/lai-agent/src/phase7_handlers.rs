//! IPC handlers for Phase 7: the Task Scheduler (`scheduler.*`, 5) and Computer Control
//! (`automation.*`, 3).
//!
//! `scheduler.*` are user actions from the app: no approval is needed to create, update, cancel
//! or list a task (scheduled agent tasks still need the user's approval for any side-effect tool).
//! `automation.*` only report status and ask for macOS permissions; actual automation actions run
//! through the agent tools, each behind its approval gate.

use std::sync::Arc;

use lai_application::automation_service::AutomationService;
use lai_application::dispatcher::RequestRouter;
use lai_application::expect_payload;
use lai_application::scheduler_service::SchedulerService;
use lai_contracts::components::scheduler::task_kind_infos;
use lai_contracts::dispatch::RequestContext;
use lai_contracts::errors::LaiResult;
use lai_contracts::ipc::{ClientEnvelope, ClientMessage, ServerEnvelope, ServerMessage};
use lai_contracts::ipc_payloads::{
    AutomationAdaptersResultPayload, AutomationPermissionResultPayload,
    AutomationStatusResultPayload, SchedulerListResultPayload, SchedulerRunsResultPayload,
    SchedulerTaskPayload,
};

use crate::handler_util::register_plain;

pub struct Phase7Handlers {
    scheduler: SchedulerService,
    automation: AutomationService,
}

impl Phase7Handlers {
    pub fn new(scheduler: SchedulerService, automation: AutomationService) -> Self {
        Self {
            scheduler,
            automation,
        }
    }

    /// Register this module's handlers on `router`, skipping types that already have one.
    pub fn register(self: &Arc<Self>, router: &RequestRouter) -> LaiResult<()> {
        register_plain!(router, self, {
            "scheduler.list" => scheduler_list,
            "scheduler.create" => scheduler_create,
            "scheduler.update" => scheduler_update,
            "scheduler.cancel" => scheduler_cancel,
            "scheduler.runs" => scheduler_runs,
            "automation.status" => automation_status,
            "automation.adapters" => automation_adapters,
            "automation.request_permission" => automation_request_permission,
        });
        Ok(())
    }

    pub async fn scheduler_list(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        expect_payload!(request, ClientMessage::SchedulerList)?;
        let tasks = self
            .scheduler
            .list_tasks()
            .await
            .map_err(|e| e.request_id(request.request_id))?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::SchedulerListResult(SchedulerListResultPayload {
                tasks,
                kinds: task_kind_infos(),
            }),
        ))
    }

    pub async fn scheduler_create(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let spec = expect_payload!(request, ClientMessage::SchedulerCreate)?;
        let task = self
            .scheduler
            .schedule(spec, &ctx.client_name)
            .await
            .map_err(|e| e.request_id(request.request_id))?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::SchedulerTask(SchedulerTaskPayload { task }),
        ))
    }

    pub async fn scheduler_update(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let update = expect_payload!(request, ClientMessage::SchedulerUpdate)?;
        let task = self
            .scheduler
            .update(update, &ctx.client_name)
            .await
            .map_err(|e| e.request_id(request.request_id))?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::SchedulerTask(SchedulerTaskPayload { task }),
        ))
    }

    pub async fn scheduler_cancel(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::SchedulerCancel)?;
        let task = self
            .scheduler
            .cancel(p.task_id, &ctx.client_name)
            .await
            .map_err(|e| e.request_id(request.request_id))?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::SchedulerTask(SchedulerTaskPayload { task }),
        ))
    }

    pub async fn scheduler_runs(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::SchedulerRuns)?;
        let runs = self
            .scheduler
            .runs(p.task_id, p.limit)
            .await
            .map_err(|e| e.request_id(request.request_id))?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::SchedulerRunsResult(SchedulerRunsResultPayload { runs }),
        ))
    }

    pub async fn automation_status(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        expect_payload!(request, ClientMessage::AutomationStatus)?;
        let status = self.automation.status().await;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::AutomationStatusResult(AutomationStatusResultPayload { status }),
        ))
    }

    pub async fn automation_adapters(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        expect_payload!(request, ClientMessage::AutomationAdapters)?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::AutomationAdaptersResult(AutomationAdaptersResultPayload {
                adapters: self.automation.adapters(),
            }),
        ))
    }

    pub async fn automation_request_permission(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::AutomationRequestPermission)?;
        let state = self
            .automation
            .request_permission(&p.target, &ctx.client_name)
            .await
            .map_err(|e| e.request_id(request.request_id))?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::AutomationPermissionResult(AutomationPermissionResultPayload {
                state,
            }),
        ))
    }
}
