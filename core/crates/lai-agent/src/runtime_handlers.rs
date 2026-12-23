//! IPC handlers for the model runtime, chat, settings, tasks, approvals, resources and power.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use lai_application::automation_service::AutomationService;
use lai_application::chat_service::ChatService;
use lai_application::cloud_account::{CloudAccount, CONNECTED_SETTING};
use lai_application::dispatcher::RequestRouter;
use lai_application::expect_payload;
use lai_application::memory::ModelMemoryGovernor;
use lai_application::memory_manager::MemoryManager;
use lai_application::model_service::ModelService;
use lai_application::permissions::PermissionService;
use lai_application::routing::HybridRouter;
use lai_application::scheduler_service::SchedulerService;
use lai_application::settings_service::SettingsService;
use lai_application::tasks::TaskRegistry;
use lai_contracts::audit::{AuditEvent, AuditOutcome, AuditSink};
use lai_contracts::base::utc_now;
use lai_contracts::chat::ChatStore;
use lai_contracts::components::memory::{ErasureTarget, Principal, PrincipalKind};
use lai_contracts::components::model_runtime::{ModelCatalog, MODEL_MEMORY_HARD_CAP_BYTES};
use lai_contracts::components::permissions::{Capability, PermissionRequest};
use lai_contracts::components::routing::{RequestRouter as _, RouteHint, RouteTier};
use lai_contracts::dispatch::{EventSink, HealthProvider, RequestContext};
use lai_contracts::errors::{json_list, LaiError, LaiResult};
use lai_contracts::ipc::{ClientEnvelope, ClientMessage, ServerEnvelope, ServerMessage};
use lai_contracts::ipc_payloads::{
    ApprovalDecidedPayload, ApprovalsListResultPayload, ChatDeltaPayload, ChatHistoryResultPayload,
    ChatSessionPayload, ChatSessionsResultPayload, DashboardSnapshotPayload, MemoryClearedPayload,
    MemoryStatsPayload, ModelEstimateResultPayload, ModelListResultPayload, ModelRegisteredPayload,
    ModelStatusPayload, PermissionsListResultPayload, PowerAckPayload, PowerEvent, RemovedPayload,
    ResourcesSnapshotPayload, RoutingStatusPayload, SettingsValuesPayload, TaskCancelResultPayload,
    TasksListResultPayload,
};
use lai_contracts::json_map;
use lai_contracts::lifecycle::OverallHealth;
use uuid::Uuid;

use crate::agent::AgentService;
use crate::chat_tools::ChatTools;
use crate::handler_util::{register_plain, register_streaming};
use crate::phase3_handlers::Phase3Handlers;

/// Constructor arguments of [`RuntimeHandlers`] (Python keyword arguments).
pub struct RuntimeHandlersConfig {
    pub models: Arc<ModelService>,
    pub catalog: Arc<dyn ModelCatalog>,
    pub chat: Arc<ChatService>,
    pub chat_store: Arc<dyn ChatStore>,
    pub settings: Arc<SettingsService>,
    pub tasks: TaskRegistry,
    pub permissions: Arc<PermissionService>,
    pub governor: Arc<ModelMemoryGovernor>,
    pub health: Arc<dyn HealthProvider>,
    pub audit: Arc<dyn AuditSink>,
    pub models_dir: PathBuf,
    pub memory: Arc<MemoryManager>,
    pub agent: Option<AgentService>,
    /// Phase 7: suspended on `system.power(sleep)` and woken on `wake`.
    pub scheduler: Option<SchedulerService>,
    pub automation: Option<AutomationService>,
    pub router: Arc<HybridRouter>,
    pub cloud_account: Arc<CloudAccount>,
}

pub struct RuntimeHandlers {
    models: Arc<ModelService>,
    catalog: Arc<dyn ModelCatalog>,
    chat: Arc<ChatService>,
    chat_store: Arc<dyn ChatStore>,
    settings: Arc<SettingsService>,
    tasks: TaskRegistry,
    permissions: Arc<PermissionService>,
    governor: Arc<ModelMemoryGovernor>,
    health: Arc<dyn HealthProvider>,
    audit: Arc<dyn AuditSink>,
    models_dir: PathBuf,
    memory: Arc<MemoryManager>,
    agent: Option<AgentService>,
    scheduler: Option<SchedulerService>,
    automation: Option<AutomationService>,
    router: Arc<HybridRouter>,
    cloud_account: Arc<CloudAccount>,
    /// Tools in the normal chat (web search, apps, UI control), when the agent is available.
    chat_tools: Option<Arc<ChatTools>>,
}

/// `Path(p).expanduser()`: a leading `~` becomes `$HOME`.
fn expand_user(path: &str) -> PathBuf {
    if path == "~" || path.starts_with("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            let mut out = PathBuf::from(home);
            if path.len() > 2 {
                out.push(&path[2..]);
            }
            return out;
        }
    }
    PathBuf::from(path)
}

/// Python's non-strict `Path.resolve()`: symlinks of the longest existing prefix are resolved,
/// the rest is kept lexically normalized.
fn resolve_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let mut current = absolute.as_path();
    loop {
        if let Ok(real) = std::fs::canonicalize(current) {
            let mut out = real;
            for part in rest.iter().rev() {
                if part == ".." {
                    out.pop();
                } else if part != "." {
                    out.push(part);
                }
            }
            return out;
        }
        match (current.parent(), current.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                current = parent;
            }
            _ => return absolute,
        }
    }
}

impl RuntimeHandlers {
    pub fn new(config: RuntimeHandlersConfig) -> Self {
        let chat_tools = config.agent.clone().map(|agent| {
            let settings = config.settings.clone();
            Arc::new(ChatTools::new(
                agent,
                Arc::new(move |key: &str| settings.get(key)),
            ))
        });
        Self {
            models: config.models,
            catalog: config.catalog,
            chat: config.chat,
            chat_store: config.chat_store,
            settings: config.settings,
            tasks: config.tasks,
            permissions: config.permissions,
            governor: config.governor,
            health: config.health,
            audit: config.audit,
            models_dir: config.models_dir,
            memory: config.memory,
            agent: config.agent,
            scheduler: config.scheduler,
            automation: config.automation,
            router: config.router,
            cloud_account: config.cloud_account,
            chat_tools,
        }
    }

    /// Register this module's plain handlers, skipping types that already have one.
    pub fn register_plain(self: &Arc<Self>, router: &RequestRouter) -> LaiResult<()> {
        register_plain!(router, self, {
            "model.list" => model_list,
            "model.estimate" => model_estimate,
            "model.load" => model_load,
            "model.unload" => model_unload,
            "model.switch" => model_switch,
            "model.get_status" => model_status,
            "model.register_custom" => model_register_custom,
            "model.unregister_custom" => model_unregister_custom,
            "chat.history" => chat_history,
            "chat.new_session" => chat_new_session,
            "settings.get" => settings_get,
            "settings.update" => settings_update,
            "tasks.list" => tasks_list,
            "tasks.cancel" => tasks_cancel,
            "approvals.list" => approvals_list,
            "approvals.decide" => approvals_decide,
            "permissions.list" => permissions_list,
            "permissions.revoke" => permissions_revoke,
            "resources.snapshot" => resources_snapshot,
            "dashboard.snapshot" => dashboard_snapshot,
            "memory.stats" => memory_stats,
            "memory.clear" => memory_clear,
            "system.power" => power,
            "chat.sessions" => chat_sessions,
            "chat.rename_session" => chat_rename_session,
            "chat.set_local_only" => chat_set_local_only,
            "chat.presence" => chat_presence,
            "routing.status" => routing_status,
            "routing.set_key" => routing_set_key,
        });
        Ok(())
    }

    /// Register this module's streaming handler (`chat.send`).
    pub fn register_streaming(self: &Arc<Self>, router: &RequestRouter) -> LaiResult<()> {
        register_streaming!(router, self, {
            "chat.send" => chat_send,
        });
        Ok(())
    }

    // ------------------------------------------------------------------ models

    pub async fn model_list(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        expect_payload!(request, ClientMessage::ModelList)?;
        let models = self.models.list_models().await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::ModelListResult(ModelListResultPayload {
                models,
                status: self.models.status(),
                budget_bytes: self.governor.budget_bytes(),
                hard_cap_bytes: MODEL_MEMORY_HARD_CAP_BYTES,
                models_dir: self.models_dir.display().to_string(),
            }),
        ))
    }

    pub async fn model_estimate(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::ModelEstimate)?;
        let params = p.params.unwrap_or_else(|| self.settings.inference_params());
        let estimate = self
            .models
            .estimate(&p.model_id, Some(params.clone()))
            .await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::ModelEstimateResult(ModelEstimateResultPayload {
                model_id: p.model_id,
                params,
                estimate,
            }),
        ))
    }

    fn status_response(&self, request_id: Uuid) -> ServerEnvelope {
        ServerEnvelope::response(
            request_id,
            ServerMessage::ModelStatus(ModelStatusPayload {
                status: self.models.status(),
            }),
        )
    }

    pub async fn model_load(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::ModelLoad)?;
        self.models
            .load(
                &p.model_id,
                p.params,
                &ctx.client_name,
                Some(request.request_id),
            )
            .await?;
        Ok(self.status_response(request.request_id))
    }

    pub async fn model_unload(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        expect_payload!(request, ClientMessage::ModelUnload)?;
        self.models
            .unload(&ctx.client_name, Some(request.request_id))
            .await?;
        Ok(self.status_response(request.request_id))
    }

    pub async fn model_switch(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::ModelSwitch)?;
        self.models
            .switch(
                &p.model_id,
                p.params,
                &ctx.client_name,
                Some(request.request_id),
            )
            .await?;
        Ok(self.status_response(request.request_id))
    }

    pub async fn model_status(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        expect_payload!(request, ClientMessage::ModelStatus)?;
        Ok(self.status_response(request.request_id))
    }

    pub async fn model_register_custom(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::ModelRegisterCustom)?;
        // Ask before the core opens anything outside its own models folder.
        let resolved_path = resolve_path(&expand_user(&p.path));
        let resolved = resolved_path.display().to_string();
        if !resolved_path.starts_with(resolve_path(&self.models_dir)) {
            let mut permission = PermissionRequest::new(
                Capability::FileRead,
                ctx.client_name.clone(),
                "Read a local model from a folder outside the assistant's models folder",
            );
            permission.resource = Some(resolved.clone());
            permission.request_id = Some(request.request_id);
            // This approval blocks the request: give up a little before its deadline so the
            // user sees "timed out" rather than the request failing underneath.
            permission.max_wait_seconds = Some(f64::max(1.0, ctx.timeout_ms as f64 / 1000.0 - 5.0));
            let decision = self.permissions.request(permission).await?;
            if !decision.allowed {
                return Err(LaiError::permission_denied(
                    "reading this model path was not approved",
                )
                .detail("reason", decision.reason));
            }
        }
        let descriptor = self.catalog.describe_path(&resolved).await?;
        self.catalog
            .register_custom(descriptor.clone(), &ctx.client_name)
            .await?;
        self.audit
            .record(
                AuditEvent::new(
                    "model.register_custom",
                    &ctx.client_name,
                    AuditOutcome::Success,
                )
                .with_request(Some(request.request_id))
                .with_details(json_map! {
                    "model_id" => descriptor.id.clone(),
                    "path" => resolved,
                }),
            )
            .await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::ModelRegistered(ModelRegisteredPayload { model: descriptor }),
        ))
    }

    pub async fn model_unregister_custom(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::ModelUnregisterCustom)?;
        let removed = self.catalog.unregister_custom(&p.model_id).await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::ModelUnregistered(RemovedPayload { removed }),
        ))
    }

    // ------------------------------------------------------------------ chat

    pub async fn chat_send(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
        events: Arc<dyn EventSink>,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::ChatSend)?;
        let request_id = request.request_id;
        let mut tool_run = None;
        let session = self.chat.session(p.session_id).await?;
        let session_id = session.id;
        // Keep the conversation marked in use for the whole request (tool run included), so a
        // "new chat" meanwhile does not hand the same blank conversation out again.
        let _hold = self.chat.hold(session_id);
        // An on-demand local model serves the whole turn: tool check, tools and reply.
        let work = self.router.work();
        // Judged before any model sees the text: a private message marks its conversation here.
        let decision = self
            .chat
            .decide(&session, &p.text, p.local_only == Some(true))
            .await?;
        let chat_tools = self
            .chat_tools
            .as_ref()
            .filter(|c| c.enabled(p.use_tools) && decision.target != RouteTier::TinyLocal);
        if let Some(chat_tools) = chat_tools {
            let (session, history) = self
                .chat
                .history(Some(session_id), 8)
                .await
                .unwrap_or((None, Vec::new()));
            // Asked again with the turns in hand: another message may have added private ones.
            let mut hint = decision.hint();
            if session.is_none_or(|s| s.local_only) {
                hint = RouteHint::default();
            }
            match chat_tools
                .route(&history, &p.text, &ctx.client_name, hint)
                .await
            {
                Ok(true) => {
                    let (on_step, on_task) = Phase3Handlers::publishers(request_id, events.clone());
                    match chat_tools
                        .run(
                            session_id,
                            &history,
                            &p.text,
                            &ctx.client_name,
                            request_id,
                            hint,
                            work.clone(),
                            on_step,
                            on_task,
                        )
                        .await
                    {
                        Ok(run) => tool_run = Some(run),
                        Err(err) => log::warn!("chat.tools_failed error={}", err.message),
                    }
                }
                Ok(false) => {}
                Err(err) => log::warn!("chat.tool_route_failed error={}", err.message),
            }
        }
        let on_delta = move |session_id: Uuid, index: i64, text: String| {
            let events = events.clone();
            async move {
                events
                    .emit(ServerEnvelope::response(
                        request_id,
                        ServerMessage::ChatDelta(ChatDeltaPayload {
                            session_id,
                            index,
                            text,
                        }),
                    ))
                    .await;
                Ok(())
            }
        };
        let known = tool_run.as_ref().and_then(|r| r.reply.clone());
        let mut reply = if let Some(known) = known {
            self.chat
                .send_known(Some(session_id), &p.text, &known, on_delta)
                .await?
        } else {
            self.chat
                .send_with_results(
                    Some(session_id),
                    &p.text,
                    tool_run.as_ref().map(|r| r.results.as_str()),
                    Some(decision),
                    p.overrides,
                    &ctx.client_name,
                    Some(request_id),
                    on_delta,
                )
                .await?
        };
        reply.tool_task_id = tool_run.map(|r| r.task.id);
        drop(work);
        Ok(ServerEnvelope::response(
            request_id,
            ServerMessage::ChatReply(reply),
        ))
    }

    pub async fn chat_history(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::ChatHistory)?;
        let (session, messages) = self.chat.history(p.session_id, p.limit).await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::ChatHistoryResult(ChatHistoryResultPayload { session, messages }),
        ))
    }

    pub async fn chat_new_session(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::ChatNewSession)?;
        let session = self.chat.new_session(p.title).await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::ChatSession(ChatSessionPayload { session }),
        ))
    }

    pub async fn chat_sessions(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::ChatSessions)?;
        let sessions = self.chat.sessions(p.limit).await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::ChatSessionsResult(ChatSessionsResultPayload { sessions }),
        ))
    }

    pub async fn chat_rename_session(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::ChatRenameSession)?;
        let session = self.chat.rename_session(p.session_id, p.title).await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::ChatSession(ChatSessionPayload { session }),
        ))
    }

    /// The user keeps a conversation on this Mac. There is no way back: what was said stays.
    pub async fn chat_set_local_only(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::ChatSetLocalOnly)?;
        let session = self.chat.mark_local_only(p.session_id).await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::ChatSession(ChatSessionPayload { session }),
        ))
    }

    // ------------------------------------------------------------------ routing

    async fn routing(&self, request_id: Uuid) -> ServerEnvelope {
        ServerEnvelope::response(
            request_id,
            ServerMessage::RoutingStatusResult(RoutingStatusPayload {
                status: self.router.status().await,
            }),
        )
    }

    pub async fn routing_status(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        expect_payload!(request, ClientMessage::RoutingStatus)?;
        Ok(self.routing(request.request_id).await)
    }

    /// Save (or, without a key, remove) a cloud provider's key. It goes to the Keychain only.
    pub async fn routing_set_key(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::RoutingSetKey)?;
        let saved = p.key.as_deref().is_some_and(|k| !k.trim().is_empty());
        let connected = self.cloud_account.set_key(&p.provider, p.key).await?;
        // Also makes the router forget earlier failures.
        self.settings
            .update(json_map! {CONNECTED_SETTING => connected}, &ctx.client_name)
            .await?;
        self.audit
            .record(
                AuditEvent::new("routing.set_key", &ctx.client_name, AuditOutcome::Success)
                    .with_request(Some(request.request_id))
                    .with_details(json_map! {"provider" => p.provider, "saved" => saved}),
            )
            .await?;
        Ok(self.routing(request.request_id).await)
    }

    pub async fn chat_presence(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::ChatPresence)?;
        self.router.chat_presence(p.open).await;
        Ok(self.routing(request.request_id).await)
    }

    // ------------------------------------------------------------------ settings

    fn values(&self, request_id: Uuid, keys: Option<&[String]>) -> LaiResult<ServerEnvelope> {
        Ok(ServerEnvelope::response(
            request_id,
            ServerMessage::SettingsValues(SettingsValuesPayload {
                values: self.settings.snapshot(keys)?,
                definitions: SettingsService::definitions(keys),
            }),
        ))
    }

    pub async fn settings_get(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::SettingsGet)?;
        self.values(request.request_id, p.keys.as_deref())
    }

    pub async fn settings_update(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::SettingsUpdate)?;
        let mut keys: Vec<String> = p.values.keys().cloned().collect();
        keys.sort();
        self.settings.update(p.values, &ctx.client_name).await?;
        self.audit
            .record(
                AuditEvent::new("settings.update", &ctx.client_name, AuditOutcome::Success)
                    .with_request(Some(request.request_id))
                    .with_details(json_map! {"keys" => json_list(keys)}),
            )
            .await?;
        self.values(request.request_id, None)
    }

    // ------------------------------------------------------------------ tasks / approvals / permissions

    pub async fn tasks_list(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        expect_payload!(request, ClientMessage::TasksList)?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::TasksListResult(TasksListResultPayload {
                tasks: self.tasks.list(),
            }),
        ))
    }

    pub async fn tasks_cancel(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::TaskCancel)?;
        let cancelled = self.tasks.cancel(p.task_id).await;
        let outcome = if cancelled {
            AuditOutcome::Success
        } else {
            AuditOutcome::Failure
        };
        self.audit
            .record(
                AuditEvent::new("task.cancel", &ctx.client_name, outcome)
                    .with_request(Some(request.request_id))
                    .with_details(json_map! {"task_id" => p.task_id.to_string()}),
            )
            .await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::TaskCancelResult(TaskCancelResultPayload {
                task_id: p.task_id,
                cancelled,
            }),
        ))
    }

    pub async fn approvals_list(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        expect_payload!(request, ClientMessage::ApprovalsList)?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::ApprovalsListResult(ApprovalsListResultPayload {
                approvals: self.permissions.pending(),
            }),
        ))
    }

    pub async fn approvals_decide(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::ApprovalDecide)?;
        self.permissions
            .decide(p.approval_id, p.allow, p.scope, p.confirm)
            .await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::ApprovalDecided(ApprovalDecidedPayload {
                approval_id: p.approval_id,
                allow: p.allow,
                scope: p.scope,
            }),
        ))
    }

    pub async fn permissions_list(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        expect_payload!(request, ClientMessage::PermissionsList)?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::PermissionsListResult(PermissionsListResultPayload {
                grants: self.permissions.list_grants().await?,
            }),
        ))
    }

    pub async fn permissions_revoke(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::PermissionRevoke)?;
        let removed = self
            .permissions
            .revoke(p.grant_id, &ctx.client_name)
            .await?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::PermissionRevoked(RemovedPayload { removed }),
        ))
    }

    // ------------------------------------------------------------------ resources / dashboard / memory / power

    pub async fn resources_snapshot(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        expect_payload!(request, ClientMessage::ResourcesSnapshot)?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::ResourcesSnapshotResult(ResourcesSnapshotPayload {
                snapshot: self.governor.snapshot().await,
            }),
        ))
    }

    pub async fn dashboard_snapshot(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        expect_payload!(request, ClientMessage::DashboardSnapshot)?;
        let components = self.health.component_health().await;
        let unhealthy = components.iter().filter(|c| !c.healthy).count();
        let health = if unhealthy == 0 {
            OverallHealth::Ok
        } else if unhealthy < components.len() {
            OverallHealth::Degraded
        } else {
            OverallHealth::Failing
        };
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::DashboardSnapshotResult(DashboardSnapshotPayload {
                model: self.models.status(),
                resources: self.governor.snapshot().await,
                tasks: self.tasks.list(),
                approvals: self.permissions.pending(),
                health,
                suspended: self.models.suspended(),
                routing: Some(self.router.status().await),
                generated_at: utc_now(),
            }),
        ))
    }

    pub async fn memory_stats(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        expect_payload!(request, ClientMessage::MemoryStats)?;
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::MemoryStatsResult(MemoryStatsPayload {
                stats: self.chat_store.stats().await?,
            }),
        ))
    }

    pub async fn memory_clear(
        &self,
        request: &ClientEnvelope,
        ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        expect_payload!(request, ClientMessage::MemoryClear)?;
        // Everything: transcripts, archive, long-term memories, summaries, agent tasks (secure
        // delete). Running agent tasks are cancelled first, or they would keep writing steps,
        // archive events and memories into the database that is being cleared.
        if let Some(agent) = &self.agent {
            agent
                .cancel_matching(&ctx.client_name, None, None, true)
                .await?;
        }
        let principal = Principal {
            kind: PrincipalKind::User,
            name: ctx.client_name.clone(),
            session_id: None,
            task_id: None,
        };
        let report = self
            .memory
            .erase(
                ErasureTarget::All,
                None,
                &principal,
                Some("memory.clear".to_string()),
                None,
            )
            .await?;
        self.chat.forget_unsaved();
        let sessions = report.removed.get("sessions").copied().unwrap_or(0);
        let messages = report.removed.get("chat_messages").copied().unwrap_or(0);
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::MemoryCleared(MemoryClearedPayload {
                sessions_deleted: sessions,
                messages_deleted: messages,
            }),
        ))
    }

    pub async fn power(
        &self,
        request: &ClientEnvelope,
        _ctx: &RequestContext,
    ) -> LaiResult<ServerEnvelope> {
        let p = expect_payload!(request, ClientMessage::Power)?;
        let mut cancelled = 0;
        if p.event == PowerEvent::Sleep {
            cancelled = self.models.suspend().await + self.router.cancel_cloud() as i64;
            if let Some(automation) = &self.automation {
                automation.on_sleep();
            }
            if let Some(scheduler) = &self.scheduler {
                scheduler.on_sleep();
            }
        } else {
            self.models.resume().await;
            if let Some(automation) = &self.automation {
                automation.on_wake();
            }
            if let Some(scheduler) = &self.scheduler {
                scheduler.on_wake();
            }
        }
        // Phase 9: sleep and wake leave a trace in core.log (scripts/mac_lifecycle_check.sh).
        log::info!(
            "core.power event={} cancelled_generations={cancelled}",
            if p.event == PowerEvent::Sleep {
                "sleep"
            } else {
                "wake"
            }
        );
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::PowerAck(PowerAckPayload {
                event: p.event,
                suspended: self.models.suspended(),
                cancelled_generations: cancelled,
                model_state: self.models.status().state.as_str().to_string(),
            }),
        ))
    }
}
