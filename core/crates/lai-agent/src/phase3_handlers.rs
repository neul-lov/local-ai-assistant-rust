//! IPC handlers for the Agent Core, the Memory Manager and the Context Lifecycle Manager.
//!
//! Every request over the socket comes from the authenticated native UI, i.e. from the user: it
//! acts with a USER principal. The model never reaches these APIs; agents use the tool registry
//! instead.

use std::path::PathBuf;
use std::sync::Arc;

use futures::FutureExt;
use uuid::Uuid;

use lai_application::chat_service::ChatService;
use lai_application::consolidation::ConsolidationService;
use lai_application::dispatcher::RequestRouter;
use lai_application::expect_payload;
use lai_application::memory_export::export_memory;
use lai_application::memory_manager::MemoryManager;
use lai_contracts::audit::{AuditEvent, AuditOutcome, AuditSink};
use lai_contracts::components::agent_core::AgentTaskRecord;
use lai_contracts::components::context::ConsolidationTrigger;
use lai_contracts::components::memory::{ErasureTarget, Principal, PrincipalKind};
use lai_contracts::dispatch::{EventSink, RequestContext};
use lai_contracts::errors::LaiResult;
use lai_contracts::ipc::{ClientEnvelope, ClientMessage, ServerEnvelope, ServerMessage};
use lai_contracts::ipc_payloads::{
    AgentDetailPayload, AgentListResultPayload, AgentResultPayload, AgentStartedPayload,
    AgentStepEventPayload, ContextConsolidatedPayload, ContextStatusResultPayload,
    MemoryDeleteTarget, MemoryDetailPayload, MemoryErasedPayload, MemoryExportedPayload,
    MemorySearchResultPayload, MemoryWriteResultPayload,
};
use lai_contracts::json_map;

use crate::agent::{AgentService, ResumeOptions, StartOptions, StepCallback, TaskCallback};
use crate::handler_util::{register_plain, register_streaming};

/// The USER principal of a request (Python `user(ctx)`).
pub fn user(ctx: &RequestContext) -> Principal {
    Principal {
        kind: PrincipalKind::User,
        name: ctx.client_name.clone(),
        session_id: None,
        task_id: None,
    }
}

pub struct Phase3Handlers {
    agent: AgentService,
    memory: Arc<MemoryManager>,
    chat: Arc<ChatService>,
    consolidation: Arc<ConsolidationService>,
    audit: Arc<dyn AuditSink>,
    exports_dir: PathBuf,
}

impl Phase3Handlers {
    pub fn new(
        agent: AgentService,
        memory: Arc<MemoryManager>,
        chat: Arc<ChatService>,
        consolidation: Arc<ConsolidationService>,
        audit: Arc<dyn AuditSink>,
        exports_dir: PathBuf,
    ) -> Self {
        Self {
            agent,
            memory,
            chat,
            consolidation,
            audit,
            exports_dir,
        }
    }

    /// Register this module's plain handlers on `router`, skipping types that already have one
    /// (Python bootstrap: `if request_type not in registered`).
    pub fn register_plain(self: &Arc<Self>, router: &RequestRouter) -> LaiResult<()> {
        register_plain!(router, self, {
            "agent.cancel" => agent_cancel,
            "agent.list" => agent_list,
            "agent.get" => agent_get,
            "memory.remember" => memory_remember,
            "memory.search" => memory_search,
            "memory.get" => memory_get,
            "memory.update" => memory_update,
            "memory.verify" => memory_verify,
            "memory.retract" => memory_retract,
            "memory.delete" => memory_delete,
            "memory.export" => memory_export,
            "context.status" => context_status,
            "context.consolidate" => context_consolidate,
        });
        Ok(())
    }

    /// Register this module's streaming handlers (`agent.run`, `agent.resume`).
    pub fn register_streaming(self: &Arc<Self>, router: &RequestRouter) -> LaiResult<()> {
        register_streaming!(router, self, {
            "agent.run" => agent_run,
            "agent.resume" => agent_resume,
        });
        Ok(())
    }

    // ------------------------------------------------------------------ agent

    /// Agent progress goes to every connected client (`publish`), not just this request: the
    /// task outlives the request that started it, and a UI that reconnects keeps receiving it.
    pub(crate) fn publishers(
        request_id: Uuid,
        events: Arc<dyn EventSink>,
    ) -> (StepCallback, TaskCallback) {
        let step_events = events.clone();
        let on_step: StepCallback = Arc::new(move |payload: AgentStepEventPayload| {
            let events = step_events.clone();
            async move {
                events
                    .publish(ServerEnvelope::response(
                        request_id,
                        ServerMessage::AgentStep(payload),
                    ))
                    .await;
            }
            .boxed()
        });
        let on_task: TaskCallback = Arc::new(move |record: AgentTaskRecord| {
            let events = events.clone();
            async move {
                events
                    .publish(ServerEnvelope::response(
                        request_id,
                        ServerMessage::AgentTask(AgentResultPayload { task: record }),
                    ))
                    .await;
            }
            .boxed()
        });
        (on_step, on_task)
    }

    pub async fn agent_run(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
        events: Arc<dyn EventSink>,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::AgentRun)?;
        let (on_step, on_task) = Self::publishers(request.request_id, events);
        let task = self
            .agent
            .start(
                &p.goal,
                StartOptions {
                    session_id: p.session_id,
                    actor: ctx.client_name.clone(),
                    allowed_tools: p.allowed_tools,
                    max_steps: p.max_steps,
                    request_id: Some(request.request_id),
                    on_step: Some(on_step),
                    on_task: Some(on_task),
                    scheduler_run_id: None,
                    context: None,
                    decided: Vec::new(),
                    local_only: p.local_only == Some(true),
                    judged: false,
                    work: None,
                },
            )
            .await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::AgentStarted(AgentStartedPayload { task }),
        ))
    }

    pub async fn agent_resume(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
        events: Arc<dyn EventSink>,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::AgentResume)?;
        let (on_step, on_task) = Self::publishers(request.request_id, events);
        let task = self
            .agent
            .start_resume(
                p.task_id,
                ResumeOptions {
                    actor: ctx.client_name.clone(),
                    request_id: Some(request.request_id),
                    on_step: Some(on_step),
                    on_task: Some(on_task),
                },
            )
            .await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::AgentStarted(AgentStartedPayload { task }),
        ))
    }

    pub async fn agent_cancel(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::AgentCancel)?;
        let task = self.agent.cancel(p.task_id, &ctx.client_name).await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::AgentResult(AgentResultPayload { task }),
        ))
    }

    pub async fn agent_list(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::AgentList)?;
        let tasks = self.agent.list_tasks(p.statuses, p.limit).await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::AgentListResult(AgentListResultPayload {
                tasks,
                tools: self.agent.tool_infos(),
            }),
        ))
    }

    pub async fn agent_get(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::AgentGet)?;
        let detail = self.agent.get(p.task_id).await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::AgentDetail(AgentDetailPayload { detail }),
        ))
    }

    // ------------------------------------------------------------------ memory

    fn write_result(
        request: &ClientEnvelope,
        result: lai_contracts::components::memory::MemoryWriteResult,
    ) -> ServerEnvelope {
        ServerEnvelope::response(
            request.request_id,
            ServerMessage::MemoryWriteResult(MemoryWriteResultPayload { result }),
        )
    }

    pub async fn memory_remember(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::MemoryRemember)?;
        let result = self
            .memory
            .remember(p.proposal, user(ctx), "remembered by the user")
            .await?;
        Ok(Self::write_result(request, result))
    }

    pub async fn memory_search(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::MemorySearch)?;
        let hits = self.memory.search(p.query, &user(ctx)).await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::MemorySearchResult(MemorySearchResultPayload { hits }),
        ))
    }

    pub async fn memory_get(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::MemoryGet)?;
        let detail = self.memory.get(p.uid, &user(ctx)).await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::MemoryDetail(MemoryDetailPayload { detail }),
        ))
    }

    pub async fn memory_update(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::MemoryUpdate)?;
        let result = self
            .memory
            .correct(
                p.uid,
                &user(ctx),
                p.content.as_deref(),
                p.object.as_deref(),
                p.importance,
                p.tags,
                &p.reason,
            )
            .await?;
        Ok(Self::write_result(request, result))
    }

    pub async fn memory_verify(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::MemoryVerify)?;
        let result = self.memory.verify(p.uid, &user(ctx)).await?;
        Ok(Self::write_result(request, result))
    }

    pub async fn memory_retract(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::MemoryRetract)?;
        let result = self.memory.retract(p.uid, &user(ctx), &p.reason).await?;
        Ok(Self::write_result(request, result))
    }

    pub async fn memory_delete(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::MemoryDelete)?;
        let mut target_id = p.target_id.clone();
        let as_uuid = Uuid::parse_str(&p.target_id).ok();
        if matches!(
            p.target,
            MemoryDeleteTarget::Memory | MemoryDeleteTarget::Session | MemoryDeleteTarget::Task
        ) {
            // Ids are stored in canonical (lowercase) form; accept any spelling of the same UUID.
            if let Some(id) = as_uuid {
                target_id = id.to_string();
            }
        }
        // Stop agent tasks that would otherwise keep writing into what is being deleted.
        match (p.target, as_uuid) {
            (MemoryDeleteTarget::Task, Some(id)) => {
                self.agent
                    .cancel_matching(&ctx.client_name, None, Some(id), false)
                    .await?;
            }
            (MemoryDeleteTarget::Session, Some(id)) => {
                self.agent
                    .cancel_matching(&ctx.client_name, Some(id), None, false)
                    .await?;
            }
            _ => {}
        }
        let target = match p.target {
            MemoryDeleteTarget::Memory => ErasureTarget::Memory,
            MemoryDeleteTarget::Session => ErasureTarget::Session,
            MemoryDeleteTarget::Event => ErasureTarget::Event,
            MemoryDeleteTarget::Task => ErasureTarget::Task,
        };
        let report = self
            .memory
            .erase(target, Some(target_id), &user(ctx), p.reason, None)
            .await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::MemoryErased(MemoryErasedPayload { report }),
        ))
    }

    pub async fn memory_export(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::MemoryExport)?;
        let (directory, files, memories, events) = export_memory(
            &self.memory,
            &user(ctx),
            &self.exports_dir,
            p.include_archive,
            p.include_sensitive,
        )
        .await?;
        self.audit
            .record(
                AuditEvent::new("memory.export", &ctx.client_name, AuditOutcome::Success)
                    .with_request(Some(request.request_id))
                    .with_details(json_map! {
                        "memories" => memories,
                        "events" => events,
                        "sensitive" => p.include_sensitive,
                    }),
            )
            .await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::MemoryExported(MemoryExportedPayload {
                directory: directory.display().to_string(),
                files,
                memories,
                events,
            }),
        ))
    }

    // ------------------------------------------------------------------ context

    pub async fn context_status(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::ContextStatus)?;
        let status = self.chat.context_status(p.session_id).await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::ContextStatusResult(ContextStatusResultPayload { status }),
        ))
    }

    pub async fn context_consolidate(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::ContextConsolidate)?;
        let before = self.chat.context_status(p.session_id).await?;
        let report = self
            .consolidation
            .consolidate(before.session_id, ConsolidationTrigger::Manual)
            .await?;
        let status = self.chat.context_status(Some(before.session_id)).await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::ContextConsolidated(ContextConsolidatedPayload { report, status }),
        ))
    }
}
