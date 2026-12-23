//! Computer Control service (Phase 7): the user-activity gate around the fixed allowlist of
//! macOS automation actions (`open_app`, `create_note`, `run_shortcut`).
//!
//! * **Allowlist only.** [`AutomationActionId`] is a closed enum; arguments are validated against
//!   each action's strict model. Unknown actions never reach the backend, and unknown argument
//!   keys (an attempt to pass a script or an extra parameter) are `ACTION_NOT_ALLOWED`.
//! * **User-activity pause.** Before every action the service reads `activity.idle_seconds` from
//!   the native helper. While the user has touched the keyboard or mouse within
//!   `automation.user_pause_seconds`, automation pauses (`paused_for_user`) and waits up to
//!   `automation.max_wait_for_idle_seconds` for them to stop. If they keep going it fails with
//!   `USER_ACTIVE`; the task is not killed, only the action is refused.
//! * **Sleep gate.** `system.power(sleep)` closes the gate: waiting and new actions fail with
//!   `SUSPENDED`; `wake` opens it again.
//! * **No synthetic input.** The service and the helper never create or post input events. The
//!   helper only reads the system idle time.
//! * **Untrusted results.** Output of an app or a shortcut is reported as `untrusted: true`.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::{watch, Mutex as AsyncMutex};
use uuid::Uuid;

use lai_contracts::audit::{AuditEvent, AuditOutcome, AuditSink};
use lai_contracts::base::{utc_now, Timestamp};
use lai_contracts::components::automation::{
    adapter_catalog, is_valid_permission_target, parse_action_arguments, AppInfo,
    AutomationActionId, AutomationAdapter, AutomationArgs, AutomationBackend, AutomationGateState,
    AutomationPermissionState, AutomationRequest, AutomationResult, AutomationStatus, ShortcutInfo,
    SHORTCUT_MAX_RUN_SECONDS, SHORTCUT_MIN_RUN_SECONDS, SHORTCUT_STOP_MARGIN_SECONDS,
};
use lai_contracts::errors::{ErrorCode, LaiError, LaiResult};
use lai_contracts::json_map;
use lai_contracts::lifecycle::{Component, HealthCheck};
use lai_contracts::JsonValue;

/// Default `automation.user_pause_seconds`.
pub const DEFAULT_USER_PAUSE_SECONDS: f64 = 2.0;
/// Default `automation.max_wait_for_idle_seconds`.
pub const DEFAULT_MAX_WAIT_IDLE_SECONDS: f64 = 20.0;
/// Default `automation.idle_poll_millis`.
pub const DEFAULT_IDLE_POLL_MILLIS: i64 = 250;
/// List sizes sent over IPC are bounded.
pub const MAX_APPS: usize = 200;
pub const MAX_SHORTCUTS: usize = 200;

const ACTOR: &str = "automation";

/// Parameters of the activity gate (from `[automation]` config).
#[derive(Clone, Debug, PartialEq)]
pub struct AutomationParams {
    pub user_pause_seconds: f64,
    pub max_wait_for_idle_seconds: f64,
    pub idle_poll: Duration,
}

impl Default for AutomationParams {
    fn default() -> Self {
        Self {
            user_pause_seconds: DEFAULT_USER_PAUSE_SECONDS,
            max_wait_for_idle_seconds: DEFAULT_MAX_WAIT_IDLE_SECONDS,
            idle_poll: Duration::from_millis(DEFAULT_IDLE_POLL_MILLIS as u64),
        }
    }
}

#[derive(Default)]
struct GateState {
    last_idle_seconds: Option<f64>,
    paused_for_user: bool,
    paused_until: Option<Timestamp>,
    last_error: Option<String>,
}

struct Inner {
    backend: Option<Arc<dyn AutomationBackend>>,
    params: AutomationParams,
    audit: Arc<dyn AuditSink>,
    state: Mutex<GateState>,
    suspended: watch::Sender<bool>,
    /// One automation action at a time: two actions never interleave their idle waits.
    gate_lock: AsyncMutex<()>,
}

/// The Computer Control service. Cheap to clone (shared state).
#[derive(Clone)]
pub struct AutomationService {
    inner: Arc<Inner>,
}

fn suspended_error() -> LaiError {
    LaiError::suspended("automation is paused while the system sleeps")
        .detail("reason", "suspended")
}

fn unavailable_error() -> LaiError {
    LaiError::automation_unavailable("the automation helper (LAINativeHelper) is not available")
        .detail("reason", "automation_unavailable")
}

fn gate_error(err: &LaiError) -> bool {
    matches!(err.code, ErrorCode::Suspended | ErrorCode::UserActive)
}

/// Helper errors that mean "this macOS permission was not granted" or "no helper".
fn remap_backend_error(mut err: LaiError) -> LaiError {
    match err.code {
        ErrorCode::NotFound => {
            err.code = ErrorCode::AutomationUnavailable;
            err.details
                .insert("reason".into(), "automation_unavailable".into());
        }
        ErrorCode::PermissionDenied => {
            err.code = ErrorCode::PermissionNotGranted;
            err.details
                .insert("reason".into(), "permission_not_granted".into());
        }
        _ => {}
    }
    err
}

/// How long a Shortcut may run: what is left of `budget` after `elapsed` (the wait for the user
/// to pause), minus a margin for the helper to stop it and answer, at most
/// [`SHORTCUT_MAX_RUN_SECONDS`]. Too little left is a `TIMEOUT` before anything runs.
pub fn shortcut_timeout(budget: Option<Duration>, elapsed: Duration) -> LaiResult<f64> {
    let Some(budget) = budget else {
        return Ok(SHORTCUT_MAX_RUN_SECONDS);
    };
    let left = budget.saturating_sub(elapsed).as_secs_f64() - SHORTCUT_STOP_MARGIN_SECONDS;
    if left < SHORTCUT_MIN_RUN_SECONDS {
        return Err(LaiError::timeout(
            "not enough time is left in this tool call to run the shortcut; nothing was run",
        )
        .detail("reason", "shortcut_not_started")
        .detail("seconds_left", left.max(0.0)));
    }
    Ok(left.min(SHORTCUT_MAX_RUN_SECONDS))
}

impl AutomationService {
    pub fn new(
        backend: Option<Arc<dyn AutomationBackend>>,
        params: AutomationParams,
        audit: Arc<dyn AuditSink>,
    ) -> Self {
        let (suspended, _) = watch::channel(false);
        Self {
            inner: Arc::new(Inner {
                backend,
                params,
                audit,
                state: Mutex::new(GateState::default()),
                suspended,
                gate_lock: AsyncMutex::new(()),
            }),
        }
    }

    // ------------------------------------------------------------------ power gate

    pub fn on_sleep(&self) {
        self.inner.suspended.send_replace(true);
        self.state().paused_until = None;
    }

    pub fn on_wake(&self) {
        self.inner.suspended.send_replace(false);
    }

    pub fn suspended(&self) -> bool {
        *self.inner.suspended.borrow()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn backend(&self) -> LaiResult<&Arc<dyn AutomationBackend>> {
        self.inner.backend.as_ref().ok_or_else(unavailable_error)
    }

    pub fn executable(&self) -> Option<String> {
        self.inner.backend.as_ref().and_then(|b| b.executable())
    }

    pub async fn helper_running(&self) -> bool {
        match &self.inner.backend {
            Some(b) => b.running_pid().await.is_some(),
            None => false,
        }
    }

    // ------------------------------------------------------------------ the gate

    /// The current gate state (`automation.status` uses it).
    pub fn gate_state(&self) -> AutomationGateState {
        let state = self.state();
        let user_active = state
            .last_idle_seconds
            .is_some_and(|idle| idle < self.inner.params.user_pause_seconds);
        AutomationGateState {
            user_active,
            paused_for_user: state.paused_for_user,
            paused_until: state.paused_until,
        }
    }

    /// Wait until the user has been idle for `user_pause_seconds`, polling up to
    /// `max_wait_for_idle_seconds`.
    ///
    /// * `Ok(idle_seconds)` — the user stopped; the paused state is cleared.
    /// * `Err(USER_ACTIVE)` — the user stayed active for the whole wait; automation stays paused
    ///   for them and nothing ran.
    /// * `Err(SUSPENDED)` — the system went to sleep while waiting (or before).
    async fn wait_until_idle(&self) -> LaiResult<f64> {
        if self.suspended() {
            return Err(suspended_error());
        }
        let max_wait = self.inner.params.max_wait_for_idle_seconds.max(0.0);
        let pause = self.inner.params.user_pause_seconds.max(0.0);
        let deadline = Instant::now() + Duration::from_secs_f64(max_wait);
        let poll = if self.inner.params.idle_poll.is_zero() {
            Duration::from_millis(10)
        } else {
            self.inner.params.idle_poll
        };
        let mut rx = self.inner.suspended.subscribe();
        loop {
            if *rx.borrow() {
                return Err(suspended_error());
            }
            let backend = self.backend()?;
            let idle = backend
                .idle_seconds()
                .await
                .map_err(|e| remap_backend_error(e))?;
            let idle = if idle.is_finite() && idle >= 0.0 {
                idle
            } else {
                0.0
            };
            {
                let mut state = self.state();
                state.last_idle_seconds = Some(idle);
                if idle >= pause {
                    state.paused_for_user = false;
                    state.paused_until = None;
                    return Ok(idle);
                }
                state.paused_for_user = true;
                let remaining = deadline
                    .saturating_duration_since(Instant::now())
                    .as_secs_f64();
                state.paused_until = Some(utc_now().plus_seconds(remaining));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(LaiError::user_active(format!(
                    "the user is active (last input {idle:.1} s ago): automation is paused while they use the keyboard or mouse"
                ))
                .detail("reason", "user_active")
                .detail("idle_seconds", idle)
                .detail("user_pause_seconds", pause)
                .detail("max_wait_for_idle_seconds", max_wait));
            }
            let wait = remaining.min(poll);
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                changed = rx.changed() => {
                    if changed.is_ok() && *rx.borrow() {
                        return Err(suspended_error());
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------------ actions

    /// Run one allowlisted action after waiting for the user to be idle.
    ///
    /// Approval gates are enforced by the agent tools that call this (open_app / create_note need
    /// an `app.control` grant, run_shortcut a fresh confirmed approval); this method is the
    /// allowlist, argument validation, activity gate and native call.
    pub async fn execute(&self, request: AutomationRequest) -> LaiResult<AutomationResult> {
        self.execute_within(request, None).await
    }

    /// `execute` within `budget` (the caller's own time limit, e.g. a tool call's). A Shortcut is
    /// started only with enough time left, and the helper terminates it before the budget ends,
    /// so it never keeps running after the caller has given up on it.
    pub async fn execute_within(
        &self,
        request: AutomationRequest,
        budget: Option<Duration>,
    ) -> LaiResult<AutomationResult> {
        let started = Instant::now();
        let action = request.action;
        // Validate the allowlist and the strict argument model before touching anything.
        let args = parse_action_arguments(action, &request.arguments)?;
        let (idle, output) = {
            let _guard = self.inner.gate_lock.lock().await;
            let idle = match self.wait_until_idle().await {
                Ok(idle) => idle,
                Err(err) if gate_error(&err) => {
                    self.audit_denied(action, request.task_id, &err).await;
                    return Err(err);
                }
                Err(err) => {
                    self.state().last_error = Some(err.message.chars().take(2000).collect());
                    return Err(err);
                }
            };
            let backend = self.backend()?;
            let result = match &args {
                AutomationArgs::OpenApp(a) => backend.open_app(&a.bundle_id).await,
                AutomationArgs::CreateNote(a) => backend.create_note(&a.title, &a.body).await,
                AutomationArgs::RunShortcut(a) => {
                    let timeout = match shortcut_timeout(budget, started.elapsed()) {
                        Ok(timeout) => timeout,
                        Err(err) => {
                            self.audit_action(
                                action,
                                request.task_id,
                                AuditOutcome::Failure,
                                Some(err.code.as_str()),
                            )
                            .await;
                            return Err(err);
                        }
                    };
                    backend
                        .run_shortcut(&a.name, a.input.as_deref(), timeout)
                        .await
                }
            };
            match result {
                Ok(output) => (idle, output),
                Err(err) => {
                    let mapped = remap_backend_error(err);
                    {
                        let mut state = self.state();
                        state.last_error = Some(mapped.message.chars().take(2000).collect());
                    }
                    let outcome = if mapped.code == ErrorCode::PermissionNotGranted {
                        AuditOutcome::Denied
                    } else {
                        AuditOutcome::Failure
                    };
                    self.audit_action(action, request.task_id, outcome, Some(mapped.code.as_str()))
                        .await;
                    return Err(mapped);
                }
            }
        };
        self.state().last_error = None;
        self.audit_action(action, request.task_id, AuditOutcome::Success, None)
            .await;
        let _ = idle;
        Ok(AutomationResult {
            ok: true,
            output,
            untrusted: true,
            error_code: None,
            error: None,
        })
    }

    /// UI-level control through the helper (`snapshot` reads, the rest act). Approval and the
    /// `automation.ui_control_enabled` switch are the calling tools' job; this adds the activity
    /// gate for actions (never act while the user types or moves the mouse), the helper's fixed
    /// boundaries and an audit entry per call (operation, app, task; never the typed text).
    pub async fn ui(
        &self,
        op: &str,
        args: JsonValue,
        task_id: Option<Uuid>,
    ) -> LaiResult<JsonValue> {
        let app = args
            .get("app")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .chars()
            .take(200)
            .collect::<String>();
        let acts = op != "snapshot";
        let _guard = self.inner.gate_lock.lock().await;
        if acts {
            if let Err(err) = self.wait_until_idle().await {
                self.audit_ui(
                    op,
                    &app,
                    task_id,
                    AuditOutcome::Denied,
                    Some(err.code.as_str()),
                )
                .await;
                return Err(err);
            }
        } else if self.suspended() {
            return Err(suspended_error());
        }
        let backend = self.backend()?;
        match backend.ui(op, args).await {
            Ok(output) => {
                self.audit_ui(op, &app, task_id, AuditOutcome::Success, None)
                    .await;
                Ok(output)
            }
            Err(err) => {
                let err = if err.code == ErrorCode::PermissionDenied {
                    remap_backend_error(err)
                } else {
                    err
                };
                let outcome = if matches!(
                    err.code,
                    ErrorCode::PermissionNotGranted | ErrorCode::ValidationFailed
                ) {
                    AuditOutcome::Denied
                } else {
                    AuditOutcome::Failure
                };
                self.audit_ui(op, &app, task_id, outcome, Some(err.code.as_str()))
                    .await;
                Err(err)
            }
        }
    }

    async fn audit_ui(
        &self,
        op: &str,
        app: &str,
        task_id: Option<Uuid>,
        outcome: AuditOutcome,
        error_code: Option<&str>,
    ) {
        let mut details = json_map! {
            "operation" => op.to_string(),
            "app" => app.to_string(),
            "task_id" => task_id.map(|t| t.to_string()),
        };
        if let Some(code) = error_code {
            details.insert("error_code".into(), code.to_string().into());
        }
        let _ = self
            .inner
            .audit
            .record(AuditEvent::new("automation.ui", ACTOR, outcome).with_details(details))
            .await;
    }

    /// The fixed allowlist of adapters.
    pub fn adapters(&self) -> Vec<AutomationAdapter> {
        adapter_catalog()
    }

    /// Read-only list of installed apps (untrusted data).
    pub async fn list_apps(&self) -> LaiResult<Vec<AppInfo>> {
        let backend = self.backend()?.clone();
        if backend.executable().is_none() {
            return Err(unavailable_error());
        }
        let apps = backend.list_apps().await.map_err(remap_backend_error)?;
        Ok(apps.into_iter().take(MAX_APPS).collect())
    }

    /// Read-only list of the user's shortcuts (untrusted data).
    pub async fn list_shortcuts(&self) -> LaiResult<Vec<ShortcutInfo>> {
        let backend = self.backend()?.clone();
        if backend.executable().is_none() {
            return Err(unavailable_error());
        }
        let shortcuts = backend
            .list_shortcuts()
            .await
            .map_err(remap_backend_error)?;
        Ok(shortcuts.into_iter().take(MAX_SHORTCUTS).collect())
    }

    /// Permission state and user activity. Starts the helper lazily when one is available.
    pub async fn status(&self) -> AutomationStatus {
        let adapter_count = adapter_catalog().len() as i64;
        let Some(backend) = self.inner.backend.as_ref() else {
            let gate = self.gate_state();
            let (idle_seconds, last_error) = {
                let state = self.state();
                (state.last_idle_seconds, state.last_error.clone())
            };
            return AutomationStatus {
                available: false,
                executable: None,
                helper_running: false,
                permission_state: AutomationPermissionState::default(),
                user_active: gate.user_active,
                idle_seconds,
                paused_for_user: gate.paused_for_user,
                adapter_count,
                shortcuts: Vec::new(),
                apps: Vec::new(),
                last_error,
            };
        };
        let executable = backend.executable();
        let available = executable.is_some();
        let mut last_error: Option<String> = None;
        let mut permissions = AutomationPermissionState::default();
        let mut extensions_shortcuts: Vec<ShortcutInfo> = Vec::new();
        let mut apps: Vec<AppInfo> = Vec::new();
        let mut idle_seconds: Option<f64> = None;
        if available {
            match backend.permissions().await {
                Ok(p) => permissions = p,
                Err(err) => {
                    let mapped = remap_backend_error(err);
                    last_error = Some(mapped.message.chars().take(2000).collect());
                }
            }
            match backend.idle_seconds().await {
                Ok(idle) if idle.is_finite() && idle >= 0.0 => {
                    idle_seconds = Some(idle);
                    let mut state = self.state();
                    state.last_idle_seconds = Some(idle);
                    if idle >= self.inner.params.user_pause_seconds {
                        state.paused_for_user = false;
                        state.paused_until = None;
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    let mapped = remap_backend_error(err);
                    last_error = Some(mapped.message.chars().take(2000).collect());
                }
            }
            match backend.list_shortcuts().await {
                Ok(list) => extensions_shortcuts = list.into_iter().take(MAX_SHORTCUTS).collect(),
                Err(err) => {
                    let mapped = remap_backend_error(err);
                    last_error = Some(mapped.message.chars().take(2000).collect());
                }
            }
            match backend.list_apps().await {
                Ok(list) => apps = list.into_iter().take(MAX_APPS).collect(),
                Err(err) => {
                    let mapped = remap_backend_error(err);
                    last_error = Some(mapped.message.chars().take(2000).collect());
                }
            }
        }
        {
            let mut state = self.state();
            if last_error.is_some() {
                state.last_error = last_error.clone();
            }
        }
        let gate = self.gate_state();
        let stored_error = self.state().last_error.clone();
        AutomationStatus {
            available,
            executable,
            helper_running: backend.running_pid().await.is_some(),
            permission_state: permissions,
            user_active: gate.user_active,
            idle_seconds,
            paused_for_user: gate.paused_for_user,
            adapter_count,
            shortcuts: extensions_shortcuts,
            apps,
            last_error: last_error.or(stored_error),
        }
    }

    /// Ask macOS for one permission (`accessibility` or a bundle id).
    pub async fn request_permission(
        &self,
        target: &str,
        actor: &str,
    ) -> LaiResult<AutomationPermissionState> {
        if !is_valid_permission_target(target) {
            return Err(LaiError::validation(
                "target must be `accessibility` or a bundle identifier",
            )
            .detail("target", target.to_string()));
        }
        let backend = self.backend()?.clone();
        if backend.executable().is_none() {
            return Err(unavailable_error());
        }
        let state = backend
            .request_permission(target)
            .await
            .map_err(remap_backend_error)?;
        self.inner
            .audit
            .record(
                AuditEvent::new(
                    "automation.permission_requested",
                    actor,
                    AuditOutcome::Success,
                )
                .with_details(json_map! {
                    "target" => target.to_string(),
                    "accessibility" => state.accessibility,
                    "automation_targets" => state.automation_targets.clone(),
                }),
            )
            .await?;
        Ok(state)
    }

    // ------------------------------------------------------------------ audit

    async fn audit_action(
        &self,
        action: AutomationActionId,
        task_id: Option<Uuid>,
        outcome: AuditOutcome,
        error_code: Option<&str>,
    ) {
        let mut details = json_map! {
            "action" => action.as_str().to_string(),
            "task_id" => task_id.map(|t| t.to_string()),
        };
        if let Some(code) = error_code {
            details.insert("error_code".into(), code.to_string().into());
        }
        let _ = self
            .inner
            .audit
            .record(AuditEvent::new("automation.execute", ACTOR, outcome).with_details(details))
            .await;
    }

    async fn audit_denied(
        &self,
        action: AutomationActionId,
        task_id: Option<Uuid>,
        err: &LaiError,
    ) {
        self.audit_action(
            action,
            task_id,
            AuditOutcome::Denied,
            Some(err.code.as_str()),
        )
        .await;
    }
}

#[async_trait]
impl Component for AutomationService {
    fn name(&self) -> &str {
        "automation"
    }

    async fn start(&self) -> lai_contracts::errors::LaiResult<()> {
        self.on_wake();
        Ok(())
    }

    async fn stop(&self) -> lai_contracts::errors::LaiResult<()> {
        if let Some(backend) = &self.inner.backend {
            backend.stop().await;
        }
        Ok(())
    }

    async fn check_health(&self) -> HealthCheck {
        match &self.inner.backend {
            None => HealthCheck::ok_with("automation unavailable (no backend)"),
            Some(b) => {
                if b.executable().is_none() {
                    HealthCheck::ok_with("automation helper not found")
                } else if b.running_pid().await.is_some() {
                    HealthCheck::ok_with("automation ready (helper running)")
                } else {
                    HealthCheck::ok_with("automation ready (helper not started)")
                }
            }
        }
    }
}
