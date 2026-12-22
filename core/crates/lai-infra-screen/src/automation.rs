//! Computer Control through `LAINativeHelper` (Phase 7).
//!
//! The native side speaks the helper's JSON-lines protocol:
//!
//! * `activity.idle_seconds` — seconds since the last keyboard or mouse input (read-only:
//!   `CGEventSource.secondsSinceLastEventType`; no event is ever created or posted);
//! * `automation.permissions` / `automation.request_permission` — Accessibility and Apple-events
//!   automation targets;
//! * `automation.list_apps`, `automation.list_shortcuts` — read-only lists;
//! * `automation.open_app`, `automation.create_note`, `automation.run_shortcut` — the three
//!   fixed, allowlisted actions. Arguments were validated by the core; the helper runs a fixed
//!   template for each and never accepts a script.
//!
//! Like the Keychain host this runs its own helper process, started on first use and stopped
//! after [`AUTOMATION_IDLE`] without use, so no helper process exists while automation is unused.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use lai_contracts::components::automation::{
    AppInfo, AutomationBackend, AutomationPermissionState, ShortcutInfo, SHORTCUT_MAX_RUN_SECONDS,
};
use lai_contracts::components::screen::ScreenHelper;
use lai_contracts::errors::{LaiError, LaiResult};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{HelperCommand, SubprocessScreenHelper, REQUEST_TIMEOUT};

/// How long the automation helper stays up after its last use.
pub const AUTOMATION_IDLE: Duration = Duration::from_secs(30);
/// Opening an app or creating a note can take a few seconds.
pub const ACTION_TIMEOUT: Duration = Duration::from_secs(30);
/// How much longer than the Shortcut's own limit the core waits for the helper's answer (the
/// helper stops the Shortcut at its limit and then answers `timeout`).
pub const SHORTCUT_ANSWER_GRACE: Duration = Duration::from_secs(3);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdleReply {
    idle_seconds: f64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AppsReply {
    apps: Vec<AppInfo>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShortcutsReply {
    shortcuts: Vec<ShortcutInfo>,
}

struct State {
    helper: tokio::sync::Mutex<Option<Arc<SubprocessScreenHelper>>>,
    generation: AtomicU64,
}

/// [`AutomationBackend`] over the native helper's automation operations.
pub struct NativeAutomation {
    resolver: crate::HelperResolver,
    log_path: Option<PathBuf>,
    idle: Duration,
    state: Arc<State>,
}

impl NativeAutomation {
    pub fn new(command: Option<HelperCommand>, log_path: Option<PathBuf>) -> Self {
        Self::with_idle(command, log_path, AUTOMATION_IDLE)
    }

    pub fn with_idle(
        command: Option<HelperCommand>,
        log_path: Option<PathBuf>,
        idle: Duration,
    ) -> Self {
        Self::with_resolver_and_idle(Arc::new(move || command.clone()), log_path, idle)
    }

    pub fn with_resolver(resolver: crate::HelperResolver, log_path: Option<PathBuf>) -> Self {
        Self::with_resolver_and_idle(resolver, log_path, AUTOMATION_IDLE)
    }

    pub fn with_resolver_and_idle(
        resolver: crate::HelperResolver,
        log_path: Option<PathBuf>,
        idle: Duration,
    ) -> Self {
        Self {
            resolver,
            log_path,
            idle,
            state: Arc::new(State {
                helper: tokio::sync::Mutex::new(None),
                generation: AtomicU64::new(0),
            }),
        }
    }

    async fn helper(&self) -> LaiResult<Arc<SubprocessScreenHelper>> {
        let mut guard = self.state.helper.lock().await;
        if let Some(helper) = guard.as_ref().filter(|h| h.is_running()) {
            return Ok(helper.clone());
        }
        let Some(command) = (self.resolver)() else {
            return Err(LaiError::automation_unavailable(
                "the automation helper (LAINativeHelper) was not found",
            ));
        };
        let helper =
            Arc::new(SubprocessScreenHelper::start(&command, self.log_path.as_deref()).await?);
        *guard = Some(helper.clone());
        Ok(helper)
    }

    fn schedule_idle_stop(&self, generation: u64) {
        let state = self.state.clone();
        let idle = self.idle;
        tokio::spawn(async move {
            tokio::time::sleep(idle).await;
            let mut guard = state.helper.lock().await;
            if state.generation.load(Ordering::SeqCst) != generation {
                return;
            }
            let helper = guard.take();
            drop(guard);
            if let Some(helper) = helper {
                helper.stop().await;
            }
        });
    }

    async fn call(&self, op: &str, args: Value, timeout: Duration) -> LaiResult<Value> {
        let generation = self.state.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let helper = self.helper().await?;
        let result = helper.call(op, args, timeout).await;
        self.schedule_idle_stop(generation);
        result
    }

    async fn call_as<T: for<'de> Deserialize<'de>>(
        &self,
        op: &str,
        args: Value,
        timeout: Duration,
    ) -> LaiResult<T> {
        let value = self.call(op, args, timeout).await?;
        serde_json::from_value(value).map_err(|e| {
            LaiError::internal("the automation helper sent an invalid answer")
                .detail("op", op)
                .detail("error", e.to_string())
        })
    }
}

#[async_trait]
impl AutomationBackend for NativeAutomation {
    fn executable(&self) -> Option<String> {
        (self.resolver)().map(|c| c.program.display().to_string())
    }

    async fn running_pid(&self) -> Option<i64> {
        let guard = self.state.helper.lock().await;
        guard
            .as_ref()
            .filter(|h| h.is_running())
            .and_then(|h| h.pid())
    }

    async fn idle_seconds(&self) -> LaiResult<f64> {
        let reply: IdleReply = self
            .call_as("activity.idle_seconds", json!({}), REQUEST_TIMEOUT)
            .await?;
        Ok(reply.idle_seconds)
    }

    async fn permissions(&self) -> LaiResult<AutomationPermissionState> {
        self.call_as("automation.permissions", json!({}), REQUEST_TIMEOUT)
            .await
    }

    async fn request_permission(&self, target: &str) -> LaiResult<AutomationPermissionState> {
        self.call_as(
            "automation.request_permission",
            json!({"target": target}),
            REQUEST_TIMEOUT,
        )
        .await
    }

    async fn list_apps(&self) -> LaiResult<Vec<AppInfo>> {
        let reply: AppsReply = self
            .call_as("automation.list_apps", json!({}), REQUEST_TIMEOUT)
            .await?;
        Ok(reply.apps)
    }

    async fn list_shortcuts(&self) -> LaiResult<Vec<ShortcutInfo>> {
        let reply: ShortcutsReply = self
            .call_as("automation.list_shortcuts", json!({}), REQUEST_TIMEOUT)
            .await?;
        Ok(reply.shortcuts)
    }

    async fn ui(&self, op: &str, args: Value) -> LaiResult<Value> {
        if !matches!(op, "snapshot" | "click" | "type" | "key" | "scroll") {
            return Err(LaiError::validation(format!("unknown UI operation {op}")));
        }
        self.call(&format!("ui.{op}"), args, ACTION_TIMEOUT).await
    }

    async fn open_app(&self, bundle_id: &str) -> LaiResult<Value> {
        self.call(
            "automation.open_app",
            json!({"bundle_id": bundle_id, "activate": false}),
            ACTION_TIMEOUT,
        )
        .await
    }

    async fn create_note(&self, title: &str, body: &str) -> LaiResult<Value> {
        self.call(
            "automation.create_note",
            json!({"title": title, "body": body}),
            ACTION_TIMEOUT,
        )
        .await
    }

    async fn run_shortcut(
        &self,
        name: &str,
        input: Option<&str>,
        timeout_seconds: f64,
    ) -> LaiResult<Value> {
        // The helper terminates the Shortcut after `timeout_seconds`; the request waits a little
        // longer so the helper's own answer (done or stopped) always arrives.
        let timeout_seconds = timeout_seconds.clamp(1.0, SHORTCUT_MAX_RUN_SECONDS);
        self.call(
            "automation.run_shortcut",
            json!({"name": name, "input": input, "timeout_seconds": timeout_seconds}),
            Duration::from_secs_f64(timeout_seconds) + SHORTCUT_ANSWER_GRACE,
        )
        .await
    }

    async fn stop(&self) {
        self.state.generation.fetch_add(1, Ordering::SeqCst);
        let helper = self.state.helper.lock().await.take();
        if let Some(helper) = helper {
            helper.stop().await;
        }
    }
}
