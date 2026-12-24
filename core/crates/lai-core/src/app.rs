//! Builds and runs the Agent Core process (port of `lai_core.bootstrap.app`).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt;
use log::Level;
use tokio::task::JoinHandle;

use lai_agent::account_tools::build_account_tools;
use lai_agent::agent::AgentService;
use lai_agent::automation_tools::build_automation_tools;
use lai_agent::browser::{BrowserConfig, BrowserManager, HostFactory};
use lai_agent::browser_tools::{build_browser_tools, build_login_tools};
use lai_agent::embedding_handlers::EmbeddingHandlers;
use lai_agent::login_handlers::LoginHandlers;
use lai_agent::logins::{LoginService, LoginServiceDeps};
use lai_agent::phase3_handlers::Phase3Handlers;
use lai_agent::phase4_handlers::Phase4Handlers;
use lai_agent::phase5_handlers::Phase5Handlers;
use lai_agent::phase6_handlers::Phase6Handlers;
use lai_agent::phase7_handlers::Phase7Handlers;
use lai_agent::runtime_handlers::{RuntimeHandlers, RuntimeHandlersConfig};
use lai_agent::scheduler_runner::AgentSchedulerRunner;
use lai_agent::screen_tools::build_screen_tools;
use lai_agent::tools::{build_default_tools, ToolRegistry};
use lai_agent::ui_tools::build_ui_tools;
use lai_agent::web::WebService;
use lai_agent::web_handlers::WebHandlers;
use lai_agent::web_tools::build_web_tools;
use lai_application::account_service::{AccountGrants, AccountService, AccountServiceDeps};
use lai_application::automation_service::{AutomationParams, AutomationService};
use lai_application::chat_service::ChatService;
use lai_application::cloud_account::CloudAccount;
use lai_application::consolidation::ConsolidationService;
use lai_application::context_manager::ContextManager;
use lai_application::dispatcher::RequestRouter;
use lai_application::embedding::{EmbeddingConfig, EmbeddingService};
use lai_application::embedding_reindex::{EmbeddingReindexer, ReindexConfig};
use lai_application::governor::{RecordedPressureSource, SystemGovernor, IDLE_INTERVALS};
use lai_application::handlers::SystemHandlers;
use lai_application::lifecycle::{AuditLifecycleMarker, LifecycleManager};
use lai_application::memory::ModelMemoryGovernor;
use lai_application::memory_manager::MemoryManager;
use lai_application::model_service::ModelService;
use lai_application::notifications::NotificationService;
use lai_application::permissions::PermissionService;
use lai_application::routing::{HybridRouter, RouterDeps};
use lai_application::scheduler_service::{SchedulerDeps, SchedulerService};
use lai_application::screen_service::ScreenService;
use lai_application::settings_service::SettingsService;
use lai_application::tasks::TaskRegistry;
use lai_contracts::audit::AuditSink;
use lai_contracts::chat::ChatStore;
use lai_contracts::components::automation::AutomationBackend;
use lai_contracts::components::browser::BrowserWorkerHost;
use lai_contracts::components::context::ContextStore;
use lai_contracts::components::embeddings::EMBEDDINGS_DIR;
use lai_contracts::components::governor::{PressureLevel, PressureSource};
use lai_contracts::components::model_runtime::{EngineHostFactory, ModelCatalog};
use lai_contracts::components::screen::{ScreenContextSource, ScreenHelperLauncher};
use lai_contracts::config::GovernorSourceKind;
use lai_contracts::errors::{LaiError, LaiResult};
use lai_contracts::lifecycle::Component;
use lai_contracts::security::PeerVerifier;
use lai_contracts::storage::BackupService;
use lai_contracts::storage::RecoveryAction;
use lai_contracts::version::CORE_VERSION;
use lai_contracts::{json_map, JsonValue};
use lai_infra_accounts::{GoogleOAuth, GoogleRest, TcpLoopbackListener};
use lai_infra_browser::{
    find_chromium, find_window_chromium, SubprocessBrowserHost, WorkerCommand,
};
use lai_infra_cloud::CloudLanguageModel;
use lai_infra_db::{
    SqliteAccountStore, SqliteAgentStore, SqliteAuditLog, SqliteChatStore, SqliteContextStore,
    SqliteDatabase, SqliteMemoryStore, SqliteModelRegistry, SqliteNotificationOutbox,
    SqlitePermissionGrantStore, SqliteSchedulerStore, SqliteSettingsStore, SqliteSiteLoginStore,
};
use lai_infra_ipc::UnixSocketIpcServer;
use lai_infra_models::{
    resolve_embedding_model, scan_embedding_models, EngineHostConfig, FilesystemModelCatalog,
    PromptStates, SubprocessEngineHostFactory,
};
use lai_infra_screen::{
    HelperCommand, NativeAutomation, NativeKeychain, NativePressure, SubprocessHelperLauncher,
};
use lai_infrastructure::logging::{log_exception, ExceptionInfo};
use lai_infrastructure::{log_event, AppSettings};
use lai_platform::paths::ensure_private_dir;
use lai_platform::process_memory::{
    group_footprint, model_process_bytes, process_group_members, HostMemoryProbe,
};
use lai_platform::{require_darwin, DarwinPeerVerifier};

use crate::adapters::{
    engine_python, native_helper, on_battery, process_env, KeychainComponent, ModelRegistryAdapter,
    ServerConnections,
};

const LOGGER: &str = "lai_core.bootstrap.app";
/// Set to `1` to run `serve` on a platform other than macOS (tests and development only).
pub const ALLOW_NON_DARWIN_ENV: &str = "LAI_ALLOW_NON_DARWIN";
const HOUSEKEEPING_EVERY: Duration = Duration::from_secs(6 * 3600);
const RECOVERY_EVERY: Duration = Duration::from_secs(15);

/// `require_darwin()`, unless `LAI_ALLOW_NON_DARWIN=1`.
pub fn require_platform() -> LaiResult<()> {
    if std::env::var(ALLOW_NON_DARWIN_ENV).is_ok_and(|v| v == "1") {
        return Ok(());
    }
    require_darwin()
}

pub fn prepare_directories(settings: &AppSettings) -> LaiResult<()> {
    for directory in [
        settings.base_dir.clone(),
        settings.run_dir(),
        settings.data_dir(),
        settings.backup_dir(),
        settings.quarantine_dir(),
        settings.log_dir(),
        settings.models_dir(),
        settings.models_dir().join(EMBEDDINGS_DIR),
        settings.uploads_dir(),
    ] {
        ensure_private_dir(&directory)?;
    }
    Ok(())
}

/// Python truthiness of a setting value.
fn truthy(value: &JsonValue) -> bool {
    match value {
        JsonValue::Null => false,
        JsonValue::Bool(b) => *b,
        JsonValue::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        JsonValue::String(s) => !s.is_empty(),
        JsonValue::Array(a) => !a.is_empty(),
        JsonValue::Object(o) => !o.is_empty(),
    }
}

fn log_error(event: &str, err: &LaiError) {
    log_exception(LOGGER, event, &ExceptionInfo::from_lai_error(err), None);
}

/// Component graph (start order):
///
/// instance_lock -> database -> audit_marker -> settings -> resource_governor -> model_runtime ->
/// browser -> screen -> keychain -> accounts -> notifications -> scheduler -> automation ->
/// ipc_server
///
/// Stopped in reverse: the IPC server stops accepting work before the model is unloaded.
///
/// Every component stays reachable as a field, like the Python object's attributes (tests and
/// diagnostics); some are only used during wiring.
#[allow(dead_code)]
pub struct CoreApplication {
    pub settings: AppSettings,
    pub database: Arc<SqliteDatabase>,
    pub audit_log: Arc<SqliteAuditLog>,
    pub router: Arc<RequestRouter>,
    pub ipc_server: Arc<UnixSocketIpcServer>,
    pub tasks: TaskRegistry,
    pub settings_service: Arc<SettingsService>,
    pub governor: Arc<ModelMemoryGovernor>,
    /// Phase 8: system pressure → throttling policy (never touches the model memory cap).
    pub system_governor: SystemGovernor,
    pub catalog: Arc<dyn ModelCatalog>,
    pub model_service: Arc<ModelService>,
    /// Hybrid routing: which model answers (cloud, tiny local, large local), and the cloud account.
    pub model_router: Arc<HybridRouter>,
    pub cloud_account: Arc<CloudAccount>,
    pub permissions: Arc<PermissionService>,
    pub chat_store: Arc<SqliteChatStore>,
    pub memory: Arc<MemoryManager>,
    /// Phase 8.5: the embedding worker (evictable lease) and the batch reindexer.
    pub embeddings: Arc<EmbeddingService>,
    pub reindexer: Arc<EmbeddingReindexer>,
    pub tools: Arc<ToolRegistry>,
    pub chromium: Option<String>,
    pub browser: BrowserManager,
    pub notifications: Arc<NotificationService>,
    pub screen: ScreenService,
    pub keychain: Arc<NativeKeychain>,
    pub web: Arc<WebService>,
    pub accounts: AccountService,
    pub logins: LoginService,
    pub scheduler: SchedulerService,
    pub automation: AutomationService,
    pub agent_store: Arc<SqliteAgentStore>,
    pub agent: AgentService,
    pub context_store: Arc<SqliteContextStore>,
    pub context: Arc<ContextManager>,
    pub consolidation: Arc<ConsolidationService>,
    pub chat: Arc<ChatService>,
    pub lifecycle: Arc<LifecycleManager>,
    background: Mutex<Vec<JoinHandle<()>>>,
}

impl CoreApplication {
    /// Python `CoreApplication(settings, peer_verifier=None, router=None)`.
    pub fn new(
        settings: AppSettings,
        peer_verifier: Option<Arc<dyn PeerVerifier>>,
        router: Option<Arc<RequestRouter>>,
    ) -> LaiResult<Self> {
        require_platform()?;
        prepare_directories(&settings)?;
        let instance_lock = Arc::new(lai_platform::InstanceLock::new(settings.lock_path()));
        let database = Arc::new(SqliteDatabase::new(
            settings.database_path(),
            settings.backup_dir(),
            settings.quarantine_dir(),
            settings.database.clone(),
        ));
        let audit_log = Arc::new(SqliteAuditLog::new(database.clone()));
        let audit: Arc<dyn AuditSink> = audit_log.clone();
        let settings_store = Arc::new(SqliteSettingsStore::new(database.clone()));
        let router = router.unwrap_or_else(|| Arc::new(RequestRouter::new()));
        let ipc_server = Arc::new(UnixSocketIpcServer::new(
            settings.socket_path(),
            settings.token_path(),
            settings.ipc.clone(),
            router.clone(),
            peer_verifier.unwrap_or_else(|| Arc::new(DarwinPeerVerifier::default())),
            audit.clone(),
            CORE_VERSION,
        ));

        // ---- Phase 2: model runtime and services
        let tasks = TaskRegistry::new();
        let settings_service = Arc::new(SettingsService::new(
            settings_store,
            settings.resources.model_memory_budget_bytes,
        ));
        let s = settings_service.clone();
        let governor = Arc::new(ModelMemoryGovernor::new(
            Arc::new(move || s.model_budget_bytes()),
            Arc::new(HostMemoryProbe::new()?),
        ));
        let g = Arc::downgrade(&governor);
        settings_service.set_reserved_source(Arc::new(move || {
            g.upgrade().map_or(0, |g| g.reserved_bytes())
        }));
        let model_registry = Arc::new(SqliteModelRegistry::new(database.clone()));
        let catalog: Arc<dyn ModelCatalog> = Arc::new(FilesystemModelCatalog::new(
            settings.models_dir(),
            settings
                .models
                .search_paths
                .iter()
                .map(|p| expand_user(p))
                .collect(),
            Arc::new(ModelRegistryAdapter(model_registry)),
        ));
        let s = settings_service.clone();
        let s2 = settings_service.clone();
        let model_service = ModelService::new(
            catalog.clone(),
            Self::engine_host_factory(&settings),
            governor.clone(),
            tasks.clone(),
            audit.clone(),
            settings.models.clone(),
            Arc::new(move || s.inference_params()),
            Some(Arc::new(move || s2.startup_model())),
        );
        {
            let s = settings_service.clone();
            model_service.set_engine_options(Arc::new(move || s.engine_options()));
        }
        let value = {
            let s = settings_service.clone();
            move |key: &str| s.get(key)
        };
        let int = {
            let value = value.clone();
            move |key: &'static str| {
                let value = value.clone();
                move || value(key).as_i64().unwrap_or_default()
            }
        };
        let flag = {
            let value = value.clone();
            move |key: &'static str| {
                let value = value.clone();
                move || truthy(&value(key))
            }
        };
        // ---- Phase 8: system Resource Governor. Throttled components read their settings through
        // `governed`, which only ever lowers what the user's settings allow; the model memory
        // budget is not among them, so the 15 GB cap stays the ceiling at every pressure level.
        let system_governor = SystemGovernor::new(
            Self::pressure_source(&settings),
            Arc::new(flag("resources.adaptive_throttling")),
            Duration::from_millis(settings.governor.sample_interval_ms.max(20) as u64),
            Some(audit.clone()),
        );
        governor.set_system_governor(system_governor.clone());
        let g = system_governor.clone();
        {
            // The user's effort on top of the governor's pacing.
            let (value, tiny) = (value.clone(), g.clone());
            model_service.set_pacing(
                Arc::new(move || {
                    g.pacing()
                        .with_effort(value("inference.effort").as_str().unwrap_or("very_low"))
                }),
                Arc::new(move || tiny.pacing()),
            );
        }
        let governed = system_governor.govern(value.clone());
        let governed_int = {
            let governed = governed.clone();
            move |key: &'static str| {
                let governed = governed.clone();
                move || governed(key).as_i64().unwrap_or_default()
            }
        };
        let governed_flag = {
            let governed = governed.clone();
            move |key: &'static str| {
                let governed = governed.clone();
                move || truthy(&governed(key))
            }
        };
        let sg = system_governor.clone();
        settings_service.add_listener(Arc::new(move |keys| sg.settings_changed(keys)));
        // A new effort applies to the running reply too.
        let ms = model_service.clone();
        settings_service.add_listener(Arc::new(move |keys| {
            if keys.iter().any(|k| k == "inference.effort") {
                let ms = ms.clone();
                tokio::spawn(async move { ms.apply_pacing().await });
            }
        }));

        // ---- Hybrid routing: every model call goes through the router. It keeps private work on
        // this Mac, sends the rest to the cloud model when one is set up, and loads a local model
        // only when one has to answer. The key is read from the Keychain for each call.
        let keychain = Arc::new(Self::keychain(&settings));
        let cloud_account = Arc::new(CloudAccount::new(Arc::new(value.clone()), keychain.clone()));
        let cloud = {
            let value = value.clone();
            Arc::new(CloudLanguageModel::new(
                cloud_account.clone(),
                Arc::new(move || {
                    let seconds = value("routing.cloud_timeout_seconds").as_u64();
                    Duration::from_secs(seconds.unwrap_or(30))
                }),
            )?)
        };
        let model_router = {
            let sg = system_governor.clone();
            HybridRouter::new(RouterDeps {
                models: model_service.clone(),
                cloud,
                account: cloud_account.clone(),
                settings: Arc::new(value.clone()),
                level: Arc::new(move || sg.level()),
                tasks: tasks.clone(),
            })
        };
        let mr = model_router.clone();
        settings_service.add_listener(Arc::new(move |keys| mr.settings_changed(keys)));
        // What the large local model has read of the recent chats, so it does not read them again.
        let prompt_states = Arc::new(PromptStates::new(settings.base_dir.join("prompt-states")));
        {
            let states = prompt_states.clone();
            model_router.set_state_dir(Arc::new(move || {
                states.dir().map(|dir| dir.to_string_lossy().into_owned())
            }));
            let (states, persist) = (prompt_states.clone(), flag("memory.persist_chat"));
            settings_service.add_listener(Arc::new(move |keys| {
                if keys.iter().any(|k| k == "memory.persist_chat") && !persist() {
                    states.clear();
                }
            }));
        }

        let permissions = Arc::new(PermissionService::new(
            Arc::new(SqlitePermissionGrantStore::new(database.clone())),
            audit.clone(),
            tasks.clone(),
            Arc::new(int("permissions.approval_timeout_seconds")),
        ));
        let chat_store = Arc::new(SqliteChatStore::new(database.clone()));

        // ---- Phase 3: long-term memory, agent core, context lifecycle
        let llm = model_router.clone();
        let memory_store = Arc::new(SqliteMemoryStore::new(database.clone()));
        // ---- Phase 8.5: Korean embeddings. The worker's memory is an evictable lease in the
        // 15 GB budget: a chat model reservation evicts it, and it never evicts anything itself.
        let embeddings_dir = settings.models_dir().join(EMBEDDINGS_DIR);
        let embeddings = {
            // Off with the AI engine too: the worker stops and indexing waits.
            let enabled = {
                let (wanted, engine) = (flag("memory.embeddings_enabled"), flag("engine.enabled"));
                move || wanted() && engine()
            };
            let model_id = {
                let value = value.clone();
                move || {
                    value("memory.embedding_model_id")
                        .as_str()
                        .unwrap_or_default()
                        .to_string()
                }
            };
            let sg = system_governor.clone();
            EmbeddingService::new(
                governor.clone(),
                Self::engine_host_factory(&settings),
                Arc::new(move || scan_embedding_models(&embeddings_dir)),
                Arc::new(|models, id| resolve_embedding_model(models, id).cloned()),
                Arc::new(enabled),
                Arc::new(model_id),
                Arc::new(move || sg.level()),
                EmbeddingConfig {
                    load_timeout_seconds: settings.models.load_timeout_seconds,
                    ..EmbeddingConfig::default()
                },
            )
        };
        // GPU: the governor counts the device's GPU use as other apps' only while the assistant
        // runs no inference itself, and the helper leaves the engine workers' GPU time out.
        {
            let (ms, ms2, emb) = (
                model_service.clone(),
                model_service.clone(),
                embeddings.clone(),
            );
            system_governor.set_own_activity(
                Arc::new(move || ms.generating()),
                Arc::new(move || {
                    let mut pids = ms2.worker_pids();
                    pids.extend(emb.status().pid);
                    pids
                }),
            );
            // Nothing to throttle while no model or browser is up and no task runs.
            let (ms, emb, running) = (model_service.clone(), embeddings.clone(), tasks.clone());
            system_governor.set_busy_source(Arc::new(move || {
                !running.is_empty() || !ms.worker_pids().is_empty() || emb.status().pid.is_some()
            }));
            let sg = system_governor.clone();
            tasks.set_on_track(Arc::new(move || sg.work_started()));
        }
        let reindexer = {
            let ms = model_service.clone();
            let sg = system_governor.clone();
            EmbeddingReindexer::new(
                embeddings.clone(),
                memory_store.clone(),
                Arc::new(move || ms.generating()),
                Arc::new(move || sg.level()),
                ReindexConfig::default(),
            )
        };
        {
            let (svc, rx) = (embeddings.clone(), reindexer.clone());
            settings_service.add_listener(Arc::new(move |keys| {
                if keys.iter().any(|k| {
                    k == "memory.embeddings_enabled"
                        || k == "memory.embedding_model_id"
                        || k == "engine.enabled"
                }) {
                    let (svc, rx) = (svc.clone(), rx.clone());
                    tokio::spawn(async move {
                        svc.refresh_models();
                        svc.settings_changed().await;
                        if let Err(err) = rx.catch_up().await {
                            log_error("memory.reindex_start_failed", &err);
                        }
                    });
                }
            }));
        }
        let memory = Arc::new(
            MemoryManager::new(memory_store, audit.clone())
                .with_agent_reads_sensitive(Arc::new(flag("memory.agent_can_read_sensitive")))
                .with_embedder(embeddings.clone())
                .with_on_erase(Arc::new(move || prompt_states.clear())),
        );
        let tool_timeout = int("agent.tool_timeout_seconds");
        let tools = Arc::new(ToolRegistry::with_timeout_cap(
            Some(permissions.clone()),
            Arc::new(move || tool_timeout() as f64),
        ));
        build_default_tools(&tools, memory.clone())?;

        // ---- Phase 4: browser manager (memory accounted apart from the model budget) and UI push
        let chromium = if settings.browser.enabled {
            find_chromium(settings.browser.chromium_path.as_deref())
        } else {
            None
        };
        let host_factory: Option<HostFactory> = match &chromium {
            Some(executable) => Some(Self::browser_host_factory(&settings, executable.clone())?),
            None => None,
        };
        let browser = BrowserManager::new(BrowserConfig {
            host_factory,
            executable: chromium.clone(),
            setting: Arc::new(governed.clone()),
            audit: audit.clone(),
            uploads_dir: settings.uploads_dir(),
            max_upload_bytes: settings.browser.max_upload_bytes,
            downloads_dir: Some(settings.downloads_dir()),
            footprint: Arc::new(|pgid| {
                let (bytes, count) = group_footprint(pgid as i32);
                (bytes, count as i64)
            }),
            backend: "cdp-pipe".into(),
            config_enabled: settings.browser.enabled,
        });
        build_browser_tools(&tools, browser.clone())?;
        let notifications = NotificationService::new(
            Arc::new(SqliteNotificationOutbox::new(database.clone())),
            permissions.clone(),
            Arc::new(value.clone()),
        );
        notifications.attach(Arc::new(ServerConnections(ipc_server.clone())));
        permissions.add_listener(notifications.approval_listener());
        let n = notifications.clone();
        browser.add_on_closed(Arc::new(move |session_id, reason| {
            let n = n.clone();
            async move {
                if let Err(err) = n.on_browser_closed(session_id, &reason).await {
                    log_error("ui.browser_notification_failed", &err);
                }
            }
            .boxed()
        }));

        // ---- Phase 5: Screen Engine (helper started only while capture is on)
        let screen = ScreenService::new(
            Some(Self::screen_launcher(&settings)),
            Arc::new(governed.clone()),
            audit.clone(),
        );
        let sc = screen.clone();
        settings_service.add_listener(Arc::new(move |keys| {
            sc.settings_changed(keys);
            if keys.iter().any(|k| k.starts_with("screen.")) {
                // Turn-off must not wait for a running capture or the loop's next tick: stop the
                // helper and discard captures right away (P5-M3).
                let sc = sc.clone();
                tokio::spawn(async move { sc.apply().await });
            }
        }));
        // Agents read the screen through the same engine (consent, exclusions, memory only).
        build_screen_tools(&tools, screen.clone())?;

        // ---- Phase 6: Account Hub (tokens only in the Keychain and in memory)
        let accounts = AccountService::new(AccountServiceDeps {
            store: Arc::new(SqliteAccountStore::new(database.clone())),
            secrets: keychain.clone(),
            oauth: Arc::new(GoogleOAuth::new(settings.accounts.clone())?),
            google: Arc::new(GoogleRest::new(&settings.accounts)?),
            loopback: Arc::new(TcpLoopbackListener),
            grants: Some(permissions.clone() as Arc<dyn AccountGrants>),
            audit: audit.clone(),
            settings: Arc::new(value.clone()),
            clock: Arc::new(lai_contracts::base::Timestamp::now),
        });
        build_account_tools(&tools, accounts.clone())?;
        // Website sign-ins: a visible window of its own for the user, saved sessions for tasks.
        let window_chromium = if settings.browser.enabled {
            find_window_chromium()
        } else {
            None
        };
        let logins = LoginService::new(LoginServiceDeps {
            store: Arc::new(SqliteSiteLoginStore::new(database.clone())),
            secrets: keychain.clone(),
            window_factory: match window_chromium {
                Some(executable) => Some(Self::browser_factory(
                    &settings,
                    executable,
                    "browser-login-worker",
                    settings.run_dir().join("sign-in"),
                )?),
                None => None,
            },
            audit: audit.clone(),
        });
        build_login_tools(&tools, browser.clone(), logins.clone())?;
        browser.set_login_sink(Arc::new(logins.clone()));
        // Web search and page reading (keyless Wikipedia by default; a Brave key in the Keychain).
        let web = Arc::new(WebService::new(
            {
                let value = value.clone();
                Arc::new(move |key: &str| value(key))
            },
            Some(keychain.clone() as Arc<dyn lai_contracts::components::accounts::SecretStore>),
        ));
        build_web_tools(&tools, web.clone())?;
        let agent_store = Arc::new(SqliteAgentStore::new(database.clone()));
        let agent = AgentService::with_limits(
            agent_store.clone(),
            tools.clone(),
            memory.clone(),
            llm.clone(),
            tasks.clone(),
            audit.clone(),
            Arc::new(int("agent.max_steps")),
            Arc::new(int("agent.max_tool_calls")),
        );
        agent.set_router(model_router.clone());
        let b = browser.clone();
        agent.add_on_finished(Arc::new(move |task_id| {
            let b = b.clone();
            async move { b.close_for_task(task_id).await }.boxed()
        }));
        let n = notifications.clone();
        agent.add_observer(Arc::new(move |record| {
            let n = n.clone();
            async move {
                if let Err(err) = n.on_task(&record).await {
                    log_error("ui.task_notification_failed", &err);
                }
            }
            .boxed()
        }));

        // ---- Phase 7: Computer Control (allowlisted automation) and Task Scheduler
        let automation = AutomationService::new(
            Self::automation_backend(&settings),
            AutomationParams {
                user_pause_seconds: settings.automation.user_pause_seconds,
                max_wait_for_idle_seconds: settings.automation.max_wait_for_idle_seconds,
                idle_poll: Duration::from_millis(
                    settings.automation.idle_poll_millis.max(10) as u64
                ),
            },
            audit.clone(),
        );
        build_automation_tools(&tools, automation.clone())?;
        // UI-level computer control: off until the user turns it on (Settings › Tools).
        build_ui_tools(
            &tools,
            automation.clone(),
            Arc::new(flag("automation.ui_control_enabled")),
        )?;
        let backup: Arc<dyn BackupService> = database.clone();
        let scheduler = SchedulerService::new(SchedulerDeps {
            store: Arc::new(SqliteSchedulerStore::new(database.clone())),
            settings: Arc::new(governed.clone()),
            on_battery: Arc::new(on_battery),
            backup: Some(backup),
            notifications: Some(notifications.clone()),
            agent_runner: Some(Arc::new(AgentSchedulerRunner::new(agent.clone()))),
            audit: audit.clone(),
            tasks: tasks.clone(),
        });
        let sc = scheduler.clone();
        settings_service.add_listener(Arc::new(move |keys| sc.settings_changed(keys)));
        // ---- AI engine power (`engine.enabled`): off stops the models, cancels replies and agent
        // tasks, and holds scheduled AI runs; on loads the model the user had loaded before. A model
        // the router had loaded on demand is loaded again when a request needs it.
        {
            let engine_on = Arc::new(flag("engine.enabled"));
            // Read when each starts, after the settings are loaded: "off" survives restarts.
            model_service.set_engine_source(engine_on.clone());
            scheduler.set_ai_gate(engine_on.clone());
            let (ms, ag, sc) = (model_service.clone(), agent.clone(), scheduler.clone());
            let switching = Arc::new(tokio::sync::Mutex::new(()));
            let (settings, mr) = (settings_service.clone(), model_router.clone());
            settings_service.add_listener(Arc::new(move |keys| {
                if !keys.iter().any(|k| k == "engine.enabled") {
                    return;
                }
                let (ms, ag, sc) = (ms.clone(), ag.clone(), sc.clone());
                let (engine_on, switching) = (engine_on.clone(), switching.clone());
                let (fallback, mr) = (settings.startup_model(), mr.clone());
                tokio::spawn(async move {
                    // One change at a time, each to the newest choice: a quick off and on would
                    // otherwise end in the order the two finish.
                    let _one = switching.lock().await;
                    let on = engine_on();
                    if on {
                        ms.set_engine_enabled(true, fallback, "user").await;
                        sc.set_ai_paused(false);
                        return;
                    }
                    sc.set_ai_paused(true);
                    for task_id in ag.running_ids() {
                        if let Err(err) = ag.cancel(task_id, "engine-off").await {
                            log_error("engine.agent_cancel_failed", &err);
                        }
                    }
                    let cloud = mr.cancel_cloud() as i64;
                    let cancelled = cloud + ms.set_engine_enabled(false, None, "user").await;
                    log::info!("engine.off cancelled_generations={cancelled}");
                });
            }));
        }
        // A level change applies at once: the scheduler re-reads its concurrency, the screen loop
        // its interval, and the browser sheds sessions over the (lower) limit.
        {
            let (sc, scr, br) = (scheduler.clone(), screen.clone(), browser.clone());
            let ms = model_service.clone();
            system_governor.add_listener(Arc::new(move |_from: PressureLevel, _to| {
                sc.kick();
                scr.settings_changed(&["screen.capture_interval_seconds".to_string()]);
                let br = br.clone();
                tokio::spawn(async move { br.housekeeping().await });
                // Running generations take the new pause between steps at once.
                let ms = ms.clone();
                tokio::spawn(async move { ms.apply_pacing().await });
            }));
        }

        let context_store = Arc::new(SqliteContextStore::new(database.clone()));
        let context = Arc::new(
            ContextManager::new(
                context_store.clone(),
                chat_store.clone(),
                memory.clone(),
                llm.clone(),
                Arc::new(governed_int("memory.context_token_budget")),
            )
            .with_retrieval_max(Arc::new(int("memory.retrieval_max_items")))
            .with_screen(Arc::new(screen.clone()) as Arc<dyn ScreenContextSource>),
        );
        let consolidation = ConsolidationService::new(
            context_store.clone(),
            memory.clone(),
            context.clone(),
            Some(agent_store.clone()),
            tasks.clone(),
            audit.clone(),
        );
        let chat = Arc::new(
            ChatService::new(
                chat_store.clone(),
                model_router.clone(),
                Arc::new(flag("memory.persist_chat")),
                memory.clone(),
                context.clone(),
                consolidation.clone(),
            )
            .with_auto_consolidate(Arc::new(governed_flag("memory.auto_consolidate"))),
        );
        let components: Vec<Arc<dyn Component>> = vec![
            instance_lock,
            database.clone(),
            Arc::new(
                AuditLifecycleMarker::new(audit.clone(), CORE_VERSION).with_recovery({
                    let database = database.clone();
                    Arc::new(move || {
                        let report = database.startup_report()?;
                        let recovery = report.recovery;
                        if recovery.action == RecoveryAction::None {
                            return None;
                        }
                        let names = |paths: &[std::path::PathBuf]| -> Vec<String> {
                            paths
                                .iter()
                                .filter_map(|p| p.file_name())
                                .map(|n| n.to_string_lossy().into_owned())
                                .collect()
                        };
                        Some(json_map! {
                            "action" => recovery.action.as_str(),
                            "reason" => recovery.reason.clone(),
                            "restored_from" => recovery
                                .restored_from
                                .as_ref()
                                .and_then(|p| p.file_name())
                                .map(|n| n.to_string_lossy().into_owned()),
                            "quarantined_files" => names(&recovery.quarantined_files),
                        })
                    })
                }),
            ),
            settings_service.clone(),
            Arc::new(system_governor.clone()),
            model_service.clone(),
            Arc::new(browser.clone()),
            Arc::new(screen.clone()),
            Arc::new(KeychainComponent(keychain.clone())),
            Arc::new(accounts.clone()),
            Arc::new(logins.clone()),
            notifications.clone(),
            Arc::new(scheduler.clone()),
            Arc::new(automation.clone()),
            ipc_server.clone(),
        ];
        let lifecycle = Arc::new(LifecycleManager::new(components, 10.0)?);

        let app = Self {
            settings,
            database,
            audit_log,
            router,
            ipc_server,
            tasks,
            settings_service,
            governor,
            system_governor,
            catalog,
            model_service,
            model_router,
            cloud_account,
            permissions,
            chat_store,
            memory,
            embeddings,
            reindexer,
            tools,
            chromium,
            browser,
            notifications,
            screen,
            keychain,
            web,
            accounts,
            logins,
            scheduler,
            automation,
            agent_store,
            agent,
            context_store,
            context,
            consolidation,
            chat,
            lifecycle,
            background: Mutex::new(Vec::new()),
        };
        app.register_runtime_handlers()?;
        let handlers = Arc::new(SystemHandlers::new(
            app.lifecycle.clone(),
            app.database.clone(),
            audit,
            CORE_VERSION,
        ));
        // Python registers each of the three only when the router has none yet.
        let registered = app.router.registered_types();
        let h = handlers.clone();
        if !registered.contains("system.ping") {
            app.router.register("system.ping", move |r, c| {
                let h = h.clone();
                async move { h.ping(&r, &c).await }
            })?;
        }
        let h = handlers.clone();
        if !registered.contains("system.health") {
            app.router.register("system.health", move |r, c| {
                let h = h.clone();
                async move { h.health(&r, &c).await }
            })?;
        }
        let h = handlers;
        if !registered.contains("storage.backup") {
            app.router.register("storage.backup", move |r, c| {
                let h = h.clone();
                async move { h.backup(&r, &c).await }
            })?;
        }
        Ok(app)
    }

    fn engine_host_factory(settings: &AppSettings) -> Arc<dyn EngineHostFactory> {
        let exe = std::env::current_exe().ok();
        let found = engine_python(exe.as_deref(), &process_env());
        let mut config = EngineHostConfig::new(
            settings.engine_log_path(),
            settings.models.load_timeout_seconds,
            Arc::new(|pid| model_process_bytes(pid as i32)),
        );
        config.python = found.python;
        config.env = found.env;
        Arc::new(SubprocessEngineHostFactory::new(config))
    }

    /// Find the helper again on every check and launch (a helper built after the core started is
    /// still found without restarting the core, P5-L8).
    fn helper_resolver() -> lai_infra_screen::HelperResolver {
        let exe = std::env::current_exe().ok();
        let env = process_env();
        Arc::new(move || native_helper(exe.as_deref(), &env).map(HelperCommand::new))
    }

    fn screen_launcher(settings: &AppSettings) -> Arc<dyn ScreenHelperLauncher> {
        Arc::new(SubprocessHelperLauncher::with_resolver(
            Self::helper_resolver(),
            Some(settings.screen_helper_log_path()),
        ))
    }

    /// Where the Resource Governor reads pressure (`governor.source`).
    fn pressure_source(settings: &AppSettings) -> Option<Arc<dyn PressureSource>> {
        let interval = Duration::from_millis(settings.governor.sample_interval_ms.max(20) as u64);
        match settings.governor.source {
            GovernorSourceKind::Native => Some(Arc::new(NativePressure::with_resolver(
                Self::helper_resolver(),
                Some(settings.screen_helper_log_path()),
                lai_infra_screen::pressure::PRESSURE_IDLE.max(interval * (IDLE_INTERVALS + 3)),
            ))),
            GovernorSourceKind::Recorded => settings
                .governor
                .recorded_trace
                .as_ref()
                .map(|path| Arc::new(RecordedPressureSource::new(expand_user(path))) as _),
            GovernorSourceKind::Disabled => None,
        }
    }

    /// The Keychain goes through its own helper process (started on use, stopped when idle).
    fn keychain(settings: &AppSettings) -> NativeKeychain {
        NativeKeychain::with_resolver(
            Self::helper_resolver(),
            Some(settings.screen_helper_log_path()),
        )
    }

    /// Computer Control goes through its own helper process (started on use, stopped when idle).
    fn automation_backend(settings: &AppSettings) -> Option<Arc<dyn AutomationBackend>> {
        Some(Arc::new(NativeAutomation::with_resolver(
            Self::helper_resolver(),
            Some(settings.screen_helper_log_path()),
        )))
    }

    fn browser_host_factory(settings: &AppSettings, executable: String) -> LaiResult<HostFactory> {
        Self::browser_factory(settings, executable, "browser-worker", settings.run_dir())
    }

    /// Hosts for one of this binary's browser worker commands.
    fn browser_factory(
        settings: &AppSettings,
        executable: String,
        command: &str,
        run_dir: PathBuf,
    ) -> LaiResult<HostFactory> {
        let current = std::env::current_exe().map_err(|e| {
            LaiError::config("could not locate the core executable for the browser worker")
                .detail("error", e.to_string())
        })?;
        let worker = WorkerCommand::new(current, [command]);
        let log_path = settings.browser_log_path();
        Ok(Arc::new(move || -> Arc<dyn BrowserWorkerHost> {
            Arc::new(SubprocessBrowserHost::new(
                worker.clone(),
                executable.clone(),
                run_dir.clone(),
                log_path.clone(),
                Arc::new(|pgid| {
                    process_group_members(pgid as i32)
                        .into_iter()
                        .map(i64::from)
                        .collect()
                }),
            ))
        }))
    }

    fn register_runtime_handlers(&self) -> LaiResult<()> {
        let health: Arc<dyn lai_contracts::dispatch::HealthProvider> = self.lifecycle.clone();
        let h = Arc::new(RuntimeHandlers::new(RuntimeHandlersConfig {
            models: self.model_service.clone(),
            catalog: self.catalog.clone(),
            chat: self.chat.clone(),
            chat_store: self.chat_store.clone(),
            settings: self.settings_service.clone(),
            tasks: self.tasks.clone(),
            permissions: self.permissions.clone(),
            governor: self.governor.clone(),
            health,
            audit: self.audit_log.clone(),
            models_dir: self.settings.models_dir(),
            memory: self.memory.clone(),
            agent: Some(self.agent.clone()),
            scheduler: Some(self.scheduler.clone()),
            automation: Some(self.automation.clone()),
            router: self.model_router.clone(),
            cloud_account: self.cloud_account.clone(),
        }));
        let p3 = Arc::new(Phase3Handlers::new(
            self.agent.clone(),
            self.memory.clone(),
            self.chat.clone(),
            self.consolidation.clone(),
            self.audit_log.clone(),
            self.settings.data_dir().join("exports"),
        ));
        let p4 = Arc::new(Phase4Handlers::new(
            self.browser.clone(),
            self.notifications.clone(),
        ));
        let p5 = Arc::new(Phase5Handlers::new(self.screen.clone()));
        let p6 = Arc::new(Phase6Handlers::new(self.accounts.clone()));
        let p7 = Arc::new(Phase7Handlers::new(
            self.scheduler.clone(),
            self.automation.clone(),
        ));
        let p85 = Arc::new(EmbeddingHandlers::new(self.reindexer.clone()));
        let web = Arc::new(WebHandlers::new(self.web.clone()));
        let logins = Arc::new(LoginHandlers::new(self.logins.clone()));
        h.register_plain(&self.router)?;
        p3.register_plain(&self.router)?;
        p4.register(&self.router)?;
        p5.register(&self.router)?;
        p6.register(&self.router)?;
        p7.register(&self.router)?;
        p85.register(&self.router)?;
        web.register(&self.router)?;
        logins.register(&self.router)?;
        h.register_streaming(&self.router)?;
        p3.register_streaming(&self.router)?;
        Ok(())
    }

    pub async fn start(self: &Arc<Self>) -> LaiResult<()> {
        self.lifecycle.start().await?;
        // Agent tasks a crash left running become `interrupted` (resumable); their in-flight
        // steps are marked `unknown_outcome` so a resume never silently repeats a side effect.
        self.agent.recover().await?;
        // Only now (agent tasks recovered) let the scheduler's loop recover interrupted runs.
        self.scheduler.kick();
        // Finish an interrupted reindex, or embed memories that have no up-to-date vector.
        let rx = self.reindexer.clone();
        let catch_up = tokio::spawn(async move {
            if let Err(err) = rx.catch_up().await {
                log_error("memory.reindex_start_failed", &err);
            }
        });
        let housekeeping = tokio::spawn(self.clone().housekeeping_loop());
        let recovery = tokio::spawn(self.clone().recovery_loop());
        self.background
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend([catch_up, housekeeping, recovery]);
        log_event(
            LOGGER,
            Level::Info,
            "core.ready",
            json_map! {"socket" => self.settings.socket_path().display().to_string()},
        );
        Ok(())
    }

    /// Retention and working-memory expiry: applied at start and every 6 hours.
    async fn housekeeping_loop(self: Arc<Self>) {
        loop {
            let days = self
                .settings_service
                .get("memory.retention_days")
                .as_i64()
                .unwrap_or_default();
            let result: LaiResult<()> = async {
                let removed = self.chat.prune_expired(days).await?;
                if removed > 0 {
                    log_event(
                        LOGGER,
                        Level::Info,
                        "memory.pruned",
                        json_map! {"messages" => removed, "retention_days" => days},
                    );
                }
                let expired = self.memory.expire_working().await?;
                if expired > 0 {
                    log_event(
                        LOGGER,
                        Level::Info,
                        "memory.working_expired",
                        json_map! {"memories" => expired},
                    );
                }
                Ok(())
            }
            .await;
            if let Err(err) = result {
                log_error("memory.prune_failed", &err);
            }
            tokio::time::sleep(HOUSEKEEPING_EVERY).await;
        }
    }

    /// Whether interrupted consolidation runs can go on without loading a large model for them:
    /// one is loaded anyway, or the cloud may read every conversation concerned.
    async fn can_recover(&self) -> bool {
        if self.model_service.loaded_model_id().is_some() {
            return true;
        }
        if !self.model_router.cloud_ready().await {
            return false;
        }
        for run in self.context_store.open_runs().await.unwrap_or_default() {
            match self.chat_store.session(run.session_id).await {
                Ok(Some(session)) if !session.local_only => {}
                _ => return false,
            }
        }
        true
    }

    /// Finish consolidation runs a crash interrupted. Runs stay safely parked until a model is at
    /// hand (old context still in use); the next long turn of the conversation finishes them too.
    async fn recovery_loop(self: Arc<Self>) {
        loop {
            // Looked at first: with nothing to finish there is nothing to wait for.
            let open = self.context_store.open_runs().await;
            if open.as_ref().is_ok_and(Vec::is_empty) {
                return;
            }
            if self.can_recover().await {
                match open {
                    Ok(_) => match self.consolidation.resume_open().await {
                        Ok(reports) => {
                            for report in reports {
                                log_event(
                                    LOGGER,
                                    Level::Info,
                                    "context.recovered",
                                    json_map! {"run_id" => report.run_id.to_string()},
                                );
                            }
                        }
                        Err(err) => log_error("context.recovery_failed", &err),
                    },
                    Err(err) => log_error("context.recovery_failed", &err),
                }
            }
            tokio::time::sleep(RECOVERY_EVERY).await;
        }
    }

    pub async fn stop(&self) -> LaiResult<()> {
        let tasks: Vec<JoinHandle<()>> =
            std::mem::take(&mut *self.background.lock().unwrap_or_else(|e| e.into_inner()));
        for task in tasks {
            task.abort();
            let _ = task.await;
        }
        // Scheduled runs first: their loop and executions stop without cancelling the agent tasks
        // they wait on, so a scheduled `agent_goal` is not recorded as failed when the agent
        // tasks are interrupted next; the next start resumes it on the same run row.
        if let Err(err) = self.scheduler.stop().await {
            log_error("scheduler.stop_failed", &err);
        }
        // Agent tasks run on their own (not inside an IPC request): stop them before the database
        // closes, leaving them interrupted and resumable.
        if let Err(err) = self.agent.shutdown().await {
            log_error("agent.shutdown_failed", &err);
        }
        self.consolidation.wait_background().await;
        // The reindex job stays `running` in the database and resumes at the next start.
        self.reindexer.shutdown().await;
        self.embeddings.unload("shutdown").await;
        self.lifecycle.stop().await?;
        log_event(LOGGER, Level::Info, "core.stopped", json_map! {});
        Ok(())
    }

    /// Start, wait for SIGTERM/SIGINT (or `stop`), then shut down gracefully.
    pub async fn run_until_signal(
        self: &Arc<Self>,
        stop: Option<Arc<tokio::sync::Notify>>,
    ) -> LaiResult<()> {
        use tokio::signal::unix::{signal, SignalKind};
        let io = |e: std::io::Error| {
            LaiError::internal("could not install signal handlers").detail("error", e.to_string())
        };
        let mut term = signal(SignalKind::terminate()).map_err(io)?;
        let mut int = signal(SignalKind::interrupt()).map_err(io)?;
        self.start().await?;
        let stop = stop.unwrap_or_default();
        let name = tokio::select! {
            _ = term.recv() => Some("SIGTERM"),
            _ = int.recv() => Some("SIGINT"),
            _ = stop.notified() => None,
        };
        if let Some(name) = name {
            log_event(
                LOGGER,
                Level::Info,
                "core.signal",
                json_map! {"signal" => name},
            );
        }
        self.stop().await
    }
}

/// `Path(p).expanduser()`.
fn expand_user(path: &str) -> PathBuf {
    if path == "~" {
        return lai_platform::home_dir();
    }
    match path.strip_prefix("~/") {
        Some(rest) => lai_platform::home_dir().join(rest),
        None => PathBuf::from(path),
    }
}
