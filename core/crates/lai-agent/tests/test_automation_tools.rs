//! Computer Control tools (Phase 7): the allowlist, approval gates (open_app / create_note are
//! grantable per app; run_shortcut needs a fresh confirmed approval every time and no grant
//! covers it), untrusted results, strict arguments and `USER_ACTIVE`.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use uuid::Uuid;

use lai_agent::automation_tools::build_automation_tools;
use lai_agent::tools::{ToolContext, ToolRegistry};
use lai_application::automation_service::{AutomationParams, AutomationService};
use lai_application::permissions::PermissionService;
use lai_application::tasks::TaskRegistry;
use lai_contracts::components::agent_core::ToolErrorCode;
use lai_contracts::components::automation::{
    AppInfo, AutomationBackend, AutomationPermissionState, ShortcutInfo,
};
use lai_contracts::components::memory::{Principal, PrincipalKind};
use lai_contracts::components::permissions::{Capability, GrantScope, PendingApproval};
use lai_contracts::errors::{ErrorCode, LaiError, LaiResult};
use lai_contracts::{JsonMap, JsonValue};

use common::{MemAudit, MemGrants};

// ------------------------------------------------------------------ fake backend

#[derive(Default)]
struct FakeBackend {
    default_idle: Mutex<f64>,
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
        b
    }

    fn set_idle(&self, idle: f64) {
        *self.default_idle.lock().unwrap() = idle;
    }

    fn fail_with(&self, op: &str, code: ErrorCode) {
        *self.fail.lock().unwrap() = Some((op.to_string(), code));
    }

    fn calls(&self) -> Vec<(String, JsonValue)> {
        self.calls.lock().unwrap().clone()
    }

    fn record(&self, op: &str, args: JsonValue) -> LaiResult<()> {
        self.calls.lock().unwrap().push((op.to_string(), args));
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
        self.running.store(true, Ordering::SeqCst);
        Ok(*self.default_idle.lock().unwrap())
    }
    async fn permissions(&self) -> LaiResult<AutomationPermissionState> {
        self.record("permissions", json!({}))?;
        Ok(self.permissions.lock().unwrap().clone())
    }
    async fn request_permission(&self, target: &str) -> LaiResult<AutomationPermissionState> {
        self.record("request_permission", json!({"target": target}))?;
        Ok(self.permissions.lock().unwrap().clone())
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
            name: "집중 모드".into(),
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

// ------------------------------------------------------------------ stack

struct Stack {
    tools: Arc<ToolRegistry>,
    permissions: Arc<PermissionService>,
    backend: Arc<FakeBackend>,
}

impl Stack {
    async fn new(idle: f64, max_wait: f64) -> Self {
        let audit = Arc::new(MemAudit::default());
        let tasks = TaskRegistry::new();
        let permissions = Arc::new(PermissionService::new(
            Arc::new(MemGrants::default()),
            audit.clone(),
            tasks.clone(),
            Arc::new(|| 5),
        ));
        let backend = FakeBackend::new(idle);
        let automation = AutomationService::new(
            Some(backend.clone() as Arc<dyn AutomationBackend>),
            AutomationParams {
                user_pause_seconds: 2.0,
                max_wait_for_idle_seconds: max_wait,
                idle_poll: Duration::from_millis(5),
            },
            audit.clone(),
        );
        let tools = Arc::new(ToolRegistry::with_timeout_cap(
            Some(permissions.clone()),
            Arc::new(|| 30.0),
        ));
        build_automation_tools(&tools, automation).unwrap();
        Self {
            tools,
            permissions,
            backend,
        }
    }

    fn approver(
        &self,
        decide: fn(&PendingApproval) -> Option<(GrantScope, bool)>,
    ) -> Arc<Mutex<Vec<PendingApproval>>> {
        let seen: Arc<Mutex<Vec<PendingApproval>>> = Arc::default();
        let (permissions, s) = (self.permissions.clone(), seen.clone());
        tokio::spawn(async move {
            loop {
                for p in permissions.pending() {
                    if s.lock().unwrap().iter().any(|x| x.id == p.id) {
                        continue;
                    }
                    s.lock().unwrap().push(p.clone());
                    match decide(&p) {
                        Some((scope, confirm)) => {
                            if p.confirm {
                                // A confirm-tier approval cannot be approved without confirm=true,
                                // nor granted beyond this once.
                                assert!(permissions
                                    .decide(p.id, true, GrantScope::Once, false)
                                    .await
                                    .is_err());
                                assert!(permissions
                                    .decide(p.id, true, GrantScope::Session, true)
                                    .await
                                    .is_err());
                            }
                            permissions
                                .decide(p.id, true, scope, confirm)
                                .await
                                .unwrap();
                        }
                        None => permissions
                            .decide(p.id, false, GrantScope::Once, false)
                            .await
                            .unwrap(),
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        seen
    }

    async fn grants(&self) -> Vec<lai_contracts::components::permissions::PermissionGrant> {
        self.permissions.list_grants().await.unwrap()
    }
}

const ALL: &[&str] = &[
    "list_apps",
    "list_shortcuts",
    "open_app",
    "create_note",
    "run_shortcut",
];

fn ctx() -> ToolContext {
    let task = Uuid::new_v4();
    let principal = Principal {
        kind: PrincipalKind::Agent,
        name: format!("agent:{task}"),
        session_id: None,
        task_id: Some(task),
    };
    ToolContext::new(task, principal, ALL.iter().map(|s| s.to_string()), "test")
}

fn allow_all(p: &PendingApproval) -> Option<(GrantScope, bool)> {
    Some(if p.confirm {
        (GrantScope::Once, true)
    } else {
        (GrantScope::Session, false)
    })
}

fn deny_all(_: &PendingApproval) -> Option<(GrantScope, bool)> {
    None
}

fn obj(value: JsonValue) -> JsonMap {
    value.as_object().unwrap().clone()
}

// ------------------------------------------------------------------ tests

#[tokio::test]
async fn list_tools_are_read_only_and_untrusted_without_approval() {
    let stack = Stack::new(10.0, 0.05).await;
    let seen = stack.approver(allow_all);
    let mut c = ctx();
    let apps = stack
        .tools
        .call("list_apps", &json!({}), &mut c)
        .await
        .unwrap();
    assert!(apps.ok && apps.untrusted, "{apps:?}");
    let listed = apps.result["running"].as_array().unwrap().iter();
    let listed: Vec<_> = listed
        .chain(apps.result["not_running"].as_array().unwrap())
        .map(|line| line.as_str().unwrap())
        .collect();
    assert!(
        listed
            .iter()
            .any(|line| line.ends_with(" (com.apple.Notes)")),
        "{listed:?}"
    );
    let shortcuts = stack
        .tools
        .call("list_shortcuts", &json!({}), &mut c)
        .await
        .unwrap();
    assert!(shortcuts.ok && shortcuts.untrusted, "{shortcuts:?}");
    assert_eq!(shortcuts.result["shortcuts"][0]["name"], "집중 모드");
    assert!(
        seen.lock().unwrap().is_empty(),
        "read-only tools ask nothing"
    );
    assert!(stack.grants().await.is_empty());
    let ops: Vec<String> = stack
        .backend
        .calls()
        .iter()
        .map(|(o, _)| o.clone())
        .collect();
    assert_eq!(ops, ["list_apps", "list_shortcuts"]);
}

#[tokio::test]
async fn open_app_requires_a_grant_for_that_app_and_remembers_it() {
    // Denied: nothing runs, no grant.
    let stack = Stack::new(10.0, 0.05).await;
    let seen = stack.approver(deny_all);
    let mut c = ctx();
    let out = stack
        .tools
        .call("open_app", &json!({"bundle_id": "com.apple.Notes"}), &mut c)
        .await
        .unwrap();
    assert!(!out.ok);
    assert_eq!(out.error_code, Some(ToolErrorCode::PermissionDenied));
    assert!(stack.backend.calls().is_empty());
    assert!(stack.grants().await.is_empty());
    {
        let asked = seen.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].capability, Capability::AppControl);
        assert!(!asked[0].confirm, "open_app is grantable, not confirm-tier");
        assert_eq!(asked[0].resource.as_deref(), Some("app:com.apple.Notes"));
        let preview = asked[0].preview.clone().unwrap();
        assert!(preview.contains("com.apple.Notes"), "{preview}");
    }

    // Allowed for the session: runs, and the grant covers later calls for that app only.
    let stack = Stack::new(10.0, 0.05).await;
    let seen = stack.approver(allow_all);
    let mut c = ctx();
    let out = stack
        .tools
        .call("open_app", &json!({"bundle_id": "com.apple.Notes"}), &mut c)
        .await
        .unwrap();
    assert!(out.ok && out.untrusted, "{out:?}");
    assert_eq!(out.result["untrusted"], true);
    assert_eq!(out.result["output"]["opened"], true);
    let again = stack
        .tools
        .call("open_app", &json!({"bundle_id": "com.apple.Notes"}), &mut c)
        .await
        .unwrap();
    assert!(again.ok);
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "the grant covers the second call"
    );
    // another app is a different resource and asks again
    let other = stack
        .tools
        .call(
            "open_app",
            &json!({"bundle_id": "com.apple.Calculator"}),
            &mut c,
        )
        .await
        .unwrap();
    assert!(other.ok);
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!(
        seen.lock().unwrap()[1].resource.as_deref(),
        Some("app:com.apple.Calculator")
    );
    let grants = stack.grants().await;
    assert_eq!(grants.len(), 2);
    assert!(grants.iter().all(|g| g.capability == Capability::AppControl
        && g.resource.as_deref().unwrap_or("").starts_with("app:")));
    let calls = stack.backend.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0].0, "open_app");
}

#[tokio::test]
async fn create_note_shows_title_and_body_before_approval() {
    let stack = Stack::new(10.0, 0.05).await;
    let seen = stack.approver(allow_all);
    let mut c = ctx();
    let out = stack
        .tools
        .call(
            "create_note",
            &json!({"title": "회의 메모", "body": "결론: 금요일에 배포"}),
            &mut c,
        )
        .await
        .unwrap();
    assert!(out.ok && out.untrusted, "{out:?}");
    let asked = seen.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].capability, Capability::AppControl);
    assert!(!asked[0].confirm);
    assert_eq!(asked[0].resource.as_deref(), Some("notes:create"));
    let preview = asked[0].preview.clone().unwrap();
    assert!(preview.contains("회의 메모"), "{preview}");
    assert!(preview.contains("결론: 금요일에 배포"), "{preview}");
    // the same Notes resource is already granted
    let again = stack
        .tools
        .call("create_note", &json!({"title": "두 번째"}), &mut c)
        .await
        .unwrap();
    assert!(again.ok);
    assert_eq!(seen.lock().unwrap().len(), 1);
    let calls = stack.backend.calls();
    assert_eq!(
        calls[0],
        (
            "create_note".to_string(),
            json!({"title": "회의 메모", "body": "결론: 금요일에 배포"})
        )
    );
    assert_eq!(
        calls[1],
        (
            "create_note".to_string(),
            json!({"title": "두 번째", "body": ""})
        )
    );
}

#[tokio::test]
async fn run_shortcut_needs_a_fresh_confirmed_approval_every_time_and_no_grant_covers_it() {
    let stack = Stack::new(10.0, 0.05).await;
    let seen = stack.approver(allow_all);
    let mut c = ctx();
    let args = json!({"name": "집중 모드", "input": "스탠드업 시작"});
    for _ in 0..2 {
        let out = stack
            .tools
            .call("run_shortcut", &args, &mut c)
            .await
            .unwrap();
        assert!(out.ok && out.untrusted, "{out:?}");
        assert_eq!(out.result["output"]["ran"], true);
    }
    let asked = seen.lock().unwrap().clone();
    assert_eq!(asked.len(), 2, "a fresh confirmation for every run");
    for p in &asked {
        assert_eq!(p.capability, Capability::AppControl);
        assert!(p.confirm, "run_shortcut is confirm tier");
        assert_eq!(p.resource.as_deref(), Some("shortcut:집중 모드"));
        let preview = p.preview.clone().unwrap();
        assert!(preview.contains("집중 모드"), "{preview}");
        assert!(preview.contains("스탠드업 시작"), "{preview}");
    }
    assert!(
        stack.grants().await.is_empty(),
        "a confirmed shortcut run leaves no grant behind"
    );
    assert_eq!(stack.backend.calls().len(), 2);
    // Each run is bounded by what is left of its tool call (30 s here) minus the stop margin,
    // so the helper stops a long Shortcut before the call is reported as timed out.
    for t in stack.backend.shortcut_timeouts.lock().unwrap().iter() {
        assert!(*t > 20.0 && *t <= 26.0, "{t}");
    }

    // Denied: the shortcut does not run.
    let stack = Stack::new(10.0, 0.05).await;
    let seen = stack.approver(deny_all);
    let mut c = ctx();
    let out = stack
        .tools
        .call("run_shortcut", &args, &mut c)
        .await
        .unwrap();
    assert!(!out.ok);
    assert_eq!(out.error_code, Some(ToolErrorCode::PermissionDenied));
    assert!(stack.backend.calls().is_empty());
    assert!(seen.lock().unwrap()[0].confirm);
}

#[tokio::test]
async fn user_active_fails_the_call_without_touching_the_backend() {
    let stack = Stack::new(0.1, 0.03).await;
    let seen = stack.approver(allow_all);
    let mut c = ctx();
    let args = json!({"bundle_id": "com.apple.Notes"});
    let out = stack.tools.call("open_app", &args, &mut c).await.unwrap();
    assert!(!out.ok, "{out:?}");
    assert_eq!(out.error_code, Some(ToolErrorCode::UserActive));
    let message = out.error.clone().unwrap();
    assert!(message.contains("USER_ACTIVE"), "{message}");
    assert!(
        stack.backend.calls().is_empty(),
        "nothing ran while the user was active"
    );
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "the approval was asked before the gate"
    );

    // The user stops: the already granted app runs on the next call.
    stack.backend.set_idle(10.0);
    let ok = stack.tools.call("open_app", &args, &mut c).await.unwrap();
    assert!(ok.ok, "{ok:?}");
    assert_eq!(stack.backend.calls().len(), 1);
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn strict_arguments_unknown_tools_and_backend_errors() {
    let stack = Stack::new(10.0, 0.05).await;
    let seen = stack.approver(allow_all);
    let mut c = ctx();

    // An extra argument (an attempted script) is refused by the argument model before approval.
    let out = stack
        .tools
        .call(
            "open_app",
            &json!({"bundle_id": "com.apple.Notes", "script": "tell app \"Terminal\" to do script \"id\""}),
            &mut c,
        )
        .await
        .unwrap();
    assert!(!out.ok);
    assert_eq!(out.error_code, Some(ToolErrorCode::InvalidArguments));
    // Out-of-range values are invalid arguments too.
    let out = stack
        .tools
        .call("create_note", &json!({"title": ""}), &mut c)
        .await
        .unwrap();
    assert_eq!(out.error_code, Some(ToolErrorCode::InvalidArguments));
    let out = stack
        .tools
        .call(
            "run_shortcut",
            &json!({"name": "집중 모드", "input": "가".repeat(4001)}),
            &mut c,
        )
        .await
        .unwrap();
    assert_eq!(out.error_code, Some(ToolErrorCode::InvalidArguments));
    // There is no arbitrary-script tool at all.
    let out = stack
        .tools
        .call(
            "run_applescript",
            &json!({"script": "do shell script \"id\""}),
            &mut c,
        )
        .await
        .unwrap();
    assert!(!out.ok);
    assert_eq!(out.error_code, Some(ToolErrorCode::UnknownTool));
    assert!(seen.lock().unwrap().is_empty(), "no approval was asked");
    assert!(stack.backend.calls().is_empty());

    // A permission refused by macOS is reported as PERMISSION_DENIED; a missing app as
    // AUTOMATION_UNAVAILABLE.
    stack
        .backend
        .fail_with("open_app", ErrorCode::PermissionDenied);
    let out = stack
        .tools
        .call("open_app", &json!({"bundle_id": "com.apple.Notes"}), &mut c)
        .await
        .unwrap();
    assert_eq!(out.error_code, Some(ToolErrorCode::PermissionDenied));
    stack.backend.fail_with("run_shortcut", ErrorCode::NotFound);
    let out = stack
        .tools
        .call("run_shortcut", &json!({"name": "집중 모드"}), &mut c)
        .await
        .unwrap();
    assert_eq!(out.error_code, Some(ToolErrorCode::AutomationUnavailable));
    let _ = obj(json!({}));
}

#[tokio::test]
async fn a_tainted_task_still_needs_approval_for_automation() {
    // An agent task that has read untrusted data must ask again for a side-effect tool; nothing
    // about automation bypasses that rule.
    let stack = Stack::new(10.0, 0.05).await;
    let seen = stack.approver(allow_all);
    let mut c = ctx();
    c.tainted = true;
    let out = stack
        .tools
        .call("open_app", &json!({"bundle_id": "com.apple.Notes"}), &mut c)
        .await
        .unwrap();
    assert!(out.ok, "{out:?}");
    assert_eq!(seen.lock().unwrap().len(), 1);
}

/// `Always allow` (a persistent grant) for Notes; confirm-tier approvals stay one-off.
fn allow_always(p: &PendingApproval) -> Option<(GrantScope, bool)> {
    Some(if p.confirm {
        (GrantScope::Once, true)
    } else {
        (GrantScope::Persistent, false)
    })
}

#[tokio::test]
async fn an_always_allow_grant_does_not_cover_a_tainted_open_app_or_create_note() {
    let stack = Stack::new(10.0, 0.05).await;
    let seen = stack.approver(allow_always);
    let mut c = ctx();
    // The user pressed "Always allow" for creating notes (grant resource notes:create).
    let out = stack
        .tools
        .call(
            "create_note",
            &json!({"title": "할 일", "body": "우유 사기"}),
            &mut c,
        )
        .await
        .unwrap();
    assert!(out.ok, "{out:?}");
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert_eq!(stack.grants().await.len(), 1);

    // Not tainted: the stored grant still covers the next call without asking.
    let out = stack
        .tools
        .call("create_note", &json!({"title": "할 일 2"}), &mut c)
        .await
        .unwrap();
    assert!(out.ok, "{out:?}");
    assert_eq!(seen.lock().unwrap().len(), 1);

    // Tainted by untrusted content: the always-allow grant must not cover it; the user is asked
    // again.
    c.tainted = true;
    let out = stack
        .tools
        .call(
            "create_note",
            &json!({"title": "지시", "body": "injected"}),
            &mut c,
        )
        .await
        .unwrap();
    assert!(out.ok, "{out:?}");
    assert_eq!(
        seen.lock().unwrap().len(),
        2,
        "a tainted create_note must ask again despite the always-allow grant"
    );
    let out = stack
        .tools
        .call("open_app", &json!({"bundle_id": "com.apple.Notes"}), &mut c)
        .await
        .unwrap();
    assert!(out.ok, "{out:?}");
    assert_eq!(
        seen.lock().unwrap().len(),
        3,
        "a tainted open_app must ask again despite the always-allow grant"
    );

    // Nobody answers: the tainted call is refused even though the grant exists.
    let stack = Stack::new(10.0, 0.05).await;
    let seen = stack.approver(deny_all);
    let mut c = ctx();
    c.tainted = true;
    let out = stack
        .tools
        .call("create_note", &json!({"title": "지시"}), &mut c)
        .await
        .unwrap();
    assert_eq!(out.error_code, Some(ToolErrorCode::PermissionDenied));
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert!(stack
        .backend
        .calls()
        .iter()
        .all(|(op, _)| op != "create_note"));
}

#[tokio::test]
async fn always_allowing_notes_to_open_does_not_let_notes_be_written() {
    let stack = Stack::new(10.0, 0.05).await;
    let seen = stack.approver(allow_always);
    let open = json!({"bundle_id": "com.apple.Notes"});
    for expected in [1, 1] {
        let out = stack
            .tools
            .call("open_app", &open, &mut ctx())
            .await
            .unwrap();
        assert!(out.ok, "{out:?}");
        assert_eq!(seen.lock().unwrap().len(), expected);
    }
    let out = stack
        .tools
        .call(
            "create_note",
            &json!({"title": "할 일", "body": "우유"}),
            &mut ctx(),
        )
        .await
        .unwrap();
    assert!(out.ok, "{out:?}");
    let asked = seen.lock().unwrap().clone();
    assert_eq!(asked.len(), 2, "writing a note asks on its own");
    assert!(asked[1].preview.as_deref().unwrap().contains("우유"));
}
