//! Computer Control (Phase 7): fixed allowlist, strict arguments, the user-activity gate
//! (`USER_ACTIVE`), sleep/wake, untrusted results and permission errors.

mod common;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::json;

use lai_application::automation_service::{AutomationParams, AutomationService};
use lai_contracts::components::automation::{
    AppInfo, AutomationActionId, AutomationBackend, AutomationPermissionState, AutomationRequest,
    ShortcutInfo,
};
use lai_contracts::errors::{ErrorCode, LaiError, LaiResult};
use lai_contracts::{JsonMap, JsonValue};

use common::MemAudit;

fn map(value: JsonValue) -> JsonMap {
    value.as_object().unwrap().clone()
}

#[derive(Default)]
struct FakeBackend {
    idles: Mutex<VecDeque<f64>>,
    default_idle: Mutex<f64>,
    idle: AtomicUsize,
    calls: Mutex<Vec<(String, JsonValue)>>,
    permissions: Mutex<AutomationPermissionState>,
    fail: Mutex<Option<(String, ErrorCode)>>,
    running: AtomicBool,
    shortcut_timeouts: Mutex<Vec<f64>>,
}

impl FakeBackend {
    fn new(idle: f64) -> Arc<Self> {
        let b = Arc::new(Self::default());
        *b.default_idle.lock().unwrap() = idle;
        *b.permissions.lock().unwrap() = AutomationPermissionState {
            accessibility: true,
            automation_targets: vec!["com.apple.Notes".into()],
        };
        b.running.store(false, Ordering::SeqCst);
        b
    }

    fn push_idle(&self, values: &[f64]) {
        let mut q = self.idles.lock().unwrap();
        q.clear();
        q.extend(values.iter().copied());
    }

    fn set_default_idle(&self, value: f64) {
        *self.default_idle.lock().unwrap() = value;
    }

    fn fail_with(&self, op: &str, code: ErrorCode) {
        *self.fail.lock().unwrap() = Some((op.to_string(), code));
    }

    fn calls(&self) -> Vec<(String, JsonValue)> {
        self.calls.lock().unwrap().clone()
    }

    fn record(&self, op: &str, args: JsonValue) -> LaiResult<()> {
        self.calls
            .lock()
            .unwrap()
            .push((op.to_string(), args.clone()));
        if let Some((fail_op, code)) = self.fail.lock().unwrap().clone() {
            if fail_op == op {
                return Err(LaiError::with_code(code, format!("{op} failed")));
            }
        }
        Ok(())
    }
}

#[async_trait]
impl AutomationBackend for FakeBackend {
    fn executable(&self) -> Option<String> {
        Some("/fake/LAINativeHelper".into())
    }
    async fn running_pid(&self) -> Option<i64> {
        self.running.load(Ordering::SeqCst).then_some(4242)
    }
    async fn idle_seconds(&self) -> LaiResult<f64> {
        self.idle.fetch_add(1, Ordering::SeqCst);
        self.running.store(true, Ordering::SeqCst);
        let next = self.idles.lock().unwrap().pop_front();
        Ok(next.unwrap_or(*self.default_idle.lock().unwrap()))
    }
    async fn permissions(&self) -> LaiResult<AutomationPermissionState> {
        self.record("permissions", json!({}))?;
        Ok(self.permissions.lock().unwrap().clone())
    }
    async fn request_permission(&self, target: &str) -> LaiResult<AutomationPermissionState> {
        self.record("request_permission", json!({"target": target}))?;
        let mut p = self.permissions.lock().unwrap();
        if target == "accessibility" {
            p.accessibility = true;
        } else if !p.automation_targets.iter().any(|t| t == target) {
            p.automation_targets.push(target.to_string());
        }
        Ok(p.clone())
    }
    async fn list_apps(&self) -> LaiResult<Vec<AppInfo>> {
        self.record("list_apps", json!({}))?;
        Ok(vec![AppInfo {
            bundle_id: "com.apple.Notes".into(),
            name: "Notes".into(),
            running: true,
        }])
    }
    async fn list_shortcuts(&self) -> LaiResult<Vec<ShortcutInfo>> {
        self.record("list_shortcuts", json!({}))?;
        Ok(vec![ShortcutInfo {
            name: "텍스트를 알림으로".into(),
        }])
    }
    async fn open_app(&self, bundle_id: &str) -> LaiResult<JsonValue> {
        self.record("open_app", json!({"bundle_id": bundle_id}))?;
        Ok(json!({"opened": true, "bundle_id": bundle_id, "activated": false}))
    }
    async fn create_note(&self, title: &str, body: &str) -> LaiResult<JsonValue> {
        self.record("create_note", json!({"title": title, "body": body}))?;
        Ok(json!({"note_id": "x-coredata://fake/1", "title": title}))
    }
    async fn run_shortcut(
        &self,
        name: &str,
        input: Option<&str>,
        timeout_seconds: f64,
    ) -> LaiResult<JsonValue> {
        self.shortcut_timeouts.lock().unwrap().push(timeout_seconds);
        self.record("run_shortcut", json!({"name": name, "input": input}))?;
        Ok(json!({"ran": true, "name": name}))
    }
    async fn stop(&self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

fn service(backend: Option<Arc<FakeBackend>>, max_wait: f64) -> (AutomationService, Arc<MemAudit>) {
    let audit = Arc::new(MemAudit::default());
    let service = AutomationService::new(
        backend.map(|b| b as Arc<dyn AutomationBackend>),
        AutomationParams {
            user_pause_seconds: 2.0,
            max_wait_for_idle_seconds: max_wait,
            idle_poll: Duration::from_millis(5),
        },
        audit.clone(),
    );
    (service, audit)
}

fn request(action: AutomationActionId, args: JsonValue) -> AutomationRequest {
    AutomationRequest {
        action,
        arguments: map(args),
        task_id: None,
    }
}

#[tokio::test]
async fn the_allowlist_and_strict_arguments_are_enforced_before_any_call() {
    let backend = FakeBackend::new(10.0);
    let (svc, audit) = service(Some(backend.clone()), 0.05);
    // unknown argument (an attempt to pass a script) is refused with ACTION_NOT_ALLOWED
    let err = svc
        .execute(request(
            AutomationActionId::OpenApp,
            json!({"bundle_id": "com.apple.Notes", "script": "tell application \"Terminal\" to do script \"id\""}),
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ActionNotAllowed);
    // invalid value is VALIDATION_FAILED
    let err = svc
        .execute(request(
            AutomationActionId::OpenApp,
            json!({"bundle_id": "not a bundle id"}),
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ValidationFailed);
    // nothing reached the backend
    assert!(backend.calls().is_empty());
    assert_eq!(backend.idle.load(Ordering::SeqCst), 0);

    // the three allowlisted actions run exactly once each and are untrusted
    let r = svc
        .execute(request(
            AutomationActionId::OpenApp,
            json!({"bundle_id": "com.apple.Notes"}),
        ))
        .await
        .unwrap();
    assert!(r.ok && r.untrusted);
    assert_eq!(r.output["opened"], true);
    let r = svc
        .execute(request(
            AutomationActionId::CreateNote,
            json!({"title": "메모", "body": "본문"}),
        ))
        .await
        .unwrap();
    assert!(r.untrusted && r.output["title"] == "메모");
    let r = svc
        .execute(request(
            AutomationActionId::RunShortcut,
            json!({"name": "텍스트를 알림으로", "input": "안녕"}),
        ))
        .await
        .unwrap();
    assert!(r.untrusted && r.output["ran"] == true);
    let ops: Vec<String> = backend.calls().iter().map(|(op, _)| op.clone()).collect();
    assert_eq!(ops, ["open_app", "create_note", "run_shortcut"]);
    // the gateway polling never reached the backend before validation passed
    assert_eq!(backend.idle.load(Ordering::SeqCst), 3);
    let audits = audit.of_type("automation.execute");
    assert_eq!(audits.len(), 3, "one audit record per executed action");
    assert!(audits
        .iter()
        .all(|a| a.outcome == lai_contracts::audit::AuditOutcome::Success));
}

#[tokio::test]
async fn user_activity_pauses_automation_and_times_out_with_user_active() {
    let backend = FakeBackend::new(0.5);
    let (svc, _audit) = service(Some(backend.clone()), 0.12);
    let started = Instant::now();
    let err = svc
        .execute(request(
            AutomationActionId::OpenApp,
            json!({"bundle_id": "com.apple.Notes"}),
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::UserActive);
    assert_eq!(err.details["reason"], "user_active");
    assert!(started.elapsed() >= Duration::from_millis(100));
    // the action never ran, and the gate reports paused_for_user
    assert!(backend.calls().is_empty());
    assert!(
        backend.idle.load(Ordering::SeqCst) >= 2,
        "kept polling for the user to stop"
    );
    let gate = svc.gate_state();
    assert!(gate.paused_for_user && gate.user_active);
    assert!(gate.paused_until.is_some());

    // the user stops: the next attempt runs and clears the pause
    backend.set_default_idle(5.0);
    let result = svc
        .execute(request(
            AutomationActionId::OpenApp,
            json!({"bundle_id": "com.apple.Notes"}),
        ))
        .await
        .unwrap();
    assert!(result.ok);
    assert_eq!(backend.calls().len(), 1);
    let gate = svc.gate_state();
    assert!(!gate.paused_for_user && !gate.user_active);
    assert!(gate.paused_until.is_none());
}

#[tokio::test]
async fn waits_until_the_user_stops_and_then_runs() {
    let backend = FakeBackend::new(10.0);
    backend.push_idle(&[0.3, 0.8, 2.5]);
    let (svc, _audit) = service(Some(backend.clone()), 1.0);
    let result = svc
        .execute(request(
            AutomationActionId::CreateNote,
            json!({"title": "할 일", "body": "물 마시기"}),
        ))
        .await
        .unwrap();
    assert!(result.ok);
    assert_eq!(backend.idle.load(Ordering::SeqCst), 3);
    assert_eq!(backend.calls().len(), 1);
    assert!(!svc.gate_state().paused_for_user);
}

#[tokio::test]
async fn sleep_cancels_a_waiting_action_and_wake_restores_automation() {
    let backend = FakeBackend::new(0.2);
    let (svc, _audit) = service(Some(backend.clone()), 5.0);
    let waiting = {
        let svc = svc.clone();
        tokio::spawn(async move {
            svc.execute(request(
                AutomationActionId::OpenApp,
                json!({"bundle_id": "com.apple.Notes"}),
            ))
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(svc.gate_state().paused_for_user);
    let started = Instant::now();
    svc.on_sleep();
    let err = waiting.await.unwrap().unwrap_err();
    assert_eq!(err.code, ErrorCode::Suspended);
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "sleep interrupts the wait"
    );
    // while asleep new actions are refused at once, nothing ran
    let err = svc
        .execute(request(
            AutomationActionId::OpenApp,
            json!({"bundle_id": "com.apple.Notes"}),
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Suspended);
    assert!(backend.calls().is_empty());

    svc.on_wake();
    backend.set_default_idle(9.0);
    let ok = svc
        .execute(request(
            AutomationActionId::OpenApp,
            json!({"bundle_id": "com.apple.Notes"}),
        ))
        .await
        .unwrap();
    assert!(ok.ok);
    assert_eq!(backend.calls().len(), 1);
}

#[tokio::test]
async fn permission_errors_are_remapped_and_absence_is_automation_unavailable() {
    let backend = FakeBackend::new(10.0);
    let (svc, _audit) = service(Some(backend.clone()), 0.05);
    backend.fail_with("create_note", ErrorCode::PermissionDenied);
    let err = svc
        .execute(request(
            AutomationActionId::CreateNote,
            json!({"title": "x"}),
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::PermissionNotGranted);
    assert_eq!(err.details["reason"], "permission_not_granted");

    backend.fail_with("run_shortcut", ErrorCode::NotFound);
    let err = svc
        .execute(request(
            AutomationActionId::RunShortcut,
            json!({"name": "없는 단축키"}),
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AutomationUnavailable);

    let (none, _audit) = service(None, 0.05);
    let err = none
        .execute(request(
            AutomationActionId::OpenApp,
            json!({"bundle_id": "com.apple.Notes"}),
        ))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::AutomationUnavailable);
    let status = none.status().await;
    assert!(!status.available);
    assert_eq!(status.adapter_count, 3);
    assert!(status.shortcuts.is_empty() && status.apps.is_empty());
    assert_eq!(status.idle_seconds, None);
}

#[tokio::test]
async fn status_and_permissions_report_helper_state() {
    let backend = FakeBackend::new(12.5);
    let (svc, _audit) = service(Some(backend.clone()), 0.05);
    let adapters = svc.adapters();
    let ids: Vec<&str> = adapters.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(ids, ["open_app", "create_note", "run_shortcut"]);
    assert_eq!(
        adapters[1].requires_permission.as_deref(),
        Some("com.apple.Notes")
    );

    let status = svc.status().await;
    assert!(status.available && status.helper_running);
    assert_eq!(status.executable.as_deref(), Some("/fake/LAINativeHelper"));
    assert_eq!(status.idle_seconds, Some(12.5));
    assert!(!status.user_active && !status.paused_for_user);
    assert!(status.permission_state.accessibility);
    assert_eq!(status.shortcuts.len(), 1);
    assert_eq!(status.apps.len(), 1);
    assert_eq!(status.adapter_count, 3);

    let state = svc
        .request_permission("com.apple.Calculator", "LocalAIAssistant")
        .await
        .unwrap();
    assert!(state
        .automation_targets
        .contains(&"com.apple.Calculator".to_string()));
    let err = svc
        .request_permission("bad target", "LocalAIAssistant")
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ValidationFailed);
    // active user detected from idle seconds
    backend.set_default_idle(0.4);
    let status = svc.status().await;
    assert!(status.user_active);
}

#[tokio::test]
async fn a_shortcut_runs_only_within_the_callers_time_budget() {
    let backend = FakeBackend::new(10.0);
    let (svc, _audit) = service(Some(backend.clone()), 1.0);
    let run = || {
        request(
            AutomationActionId::RunShortcut,
            json!({"name": "텍스트를 알림으로"}),
        )
    };

    // No budget (an IPC caller): the helper's own maximum.
    svc.execute(run()).await.unwrap();
    // A budget: what is left, minus the margin the helper needs to stop it and answer.
    svc.execute_within(run(), Some(Duration::from_secs(20)))
        .await
        .unwrap();
    {
        let timeouts = backend.shortcut_timeouts.lock().unwrap().clone();
        assert_eq!(timeouts[0], 55.0);
        assert!(timeouts[1] > 15.0 && timeouts[1] <= 16.0, "{timeouts:?}");
    }
    // Too little left: refused before anything runs.
    let err = svc
        .execute_within(run(), Some(Duration::from_secs(8)))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Timeout);
    assert_eq!(err.details["reason"], "shortcut_not_started");
    assert_eq!(
        backend.shortcut_timeouts.lock().unwrap().len(),
        2,
        "not started"
    );
}

#[test]
fn shortcut_timeout_arithmetic() {
    use lai_application::automation_service::shortcut_timeout;
    assert_eq!(shortcut_timeout(None, Duration::ZERO).unwrap(), 55.0);
    assert_eq!(
        shortcut_timeout(Some(Duration::from_secs(30)), Duration::ZERO).unwrap(),
        26.0
    );
    assert_eq!(
        shortcut_timeout(Some(Duration::from_secs(30)), Duration::from_secs(22))
            .unwrap_err()
            .code,
        ErrorCode::Timeout
    );
    assert_eq!(
        shortcut_timeout(Some(Duration::from_secs(120)), Duration::ZERO).unwrap(),
        55.0
    );
}
