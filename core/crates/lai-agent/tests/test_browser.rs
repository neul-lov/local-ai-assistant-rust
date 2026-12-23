//! Browser Manager and browser tools (port of the manager / tool parts of
//! tests/integration/test_phase4_browser.py).
//!
//! The Python tests drive a real headless Chromium against a local web server. Here the worker is
//! `FakeHost`, a scripted stand-in that speaks the worker protocol with the worker's
//! classification and re-check rules, so what is tested is the application side: the origin
//! policy checks, approvals (origin / confirm tier), upload-folder rules, password stripping,
//! session limits, memory limits, crash handling and closing a task's browser.

mod common;

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt;
use uuid::Uuid;

use lai_agent::agent::{AgentService, StartOptions};
use lai_agent::browser::{
    navigation_retry_delay, retryable_navigation_error, BrowserConfig, BrowserManager,
};
use lai_agent::browser_tools::{build_browser_tools, build_login_tools};
use lai_agent::logins::{LoginService, LoginServiceDeps};
use lai_agent::tools::{build_default_tools, ToolContext, ToolRegistry};
use lai_application::governor::{RecordedPressureSource, SystemGovernor};
use lai_application::memory_manager::MemoryManager;
use lai_application::permissions::PermissionService;
use lai_application::tasks::TaskRegistry;
use lai_contracts::components::accounts::{Secret, SecretStore};
use lai_contracts::components::agent_core::{
    AgentPhase, AgentTaskStatus, ToolErrorCode, ToolOutcome,
};
use lai_contracts::components::browser::{ActionClass, BrowserWorkerHost};
use lai_contracts::components::logins::{SiteLogin, SiteLoginStore};
use lai_contracts::components::memory::{Principal, PrincipalKind};
use lai_contracts::components::permissions::{GrantScope, PendingApproval};
use lai_contracts::errors::{ErrorKind, LaiError, LaiResult};
use lai_contracts::ipc_payloads::{LoginsAnswerPayload, LoginsSavePayload};
use lai_contracts::lifecycle::Component;
use lai_contracts::settings::setting_definitions;
use lai_contracts::{json_map, JsonMap, JsonValue};
use serde_json::json;

use common::browser_host::{Hosts, BASE, INJECTION};
use common::memstore::MemStore;
use common::{MemAgentStore, MemAudit, MemGrants, Reply, ScriptedLm};

const ALL_BROWSER: [&str; 10] = [
    "browser_open",
    "browser_snapshot",
    "browser_click",
    "browser_type",
    "browser_select",
    "browser_press",
    "browser_scroll",
    "browser_back",
    "browser_upload",
    "browser_downloads",
];

struct Fx {
    lm: Arc<ScriptedLm>,
    tools: Arc<ToolRegistry>,
    permissions: Arc<PermissionService>,
    agent: AgentService,
    audit: Arc<MemAudit>,
    manager: BrowserManager,
    settings: Arc<Mutex<JsonMap>>,
    hosts: Hosts,
    uploads: std::path::PathBuf,
    closed: Arc<Mutex<Vec<(Uuid, String)>>>,
    /// When set, the manager reads its settings through this Resource Governor (as in the core).
    governor: Arc<Mutex<Option<SystemGovernor>>>,
    _dir: tempfile::TempDir,
}

impl Fx {
    async fn new() -> Self {
        let audit = Arc::new(MemAudit::default());
        let tasks = TaskRegistry::new();
        let permissions = Arc::new(PermissionService::new(
            Arc::new(MemGrants::default()),
            audit.clone(),
            tasks.clone(),
            Arc::new(|| 2),
        ));
        let memory = Arc::new(MemoryManager::new(
            Arc::new(MemStore::default()),
            audit.clone(),
        ));
        let tools = Arc::new(ToolRegistry::with_timeout_cap(
            Some(permissions.clone()),
            Arc::new(|| 5.0),
        ));
        build_default_tools(&tools, memory.clone()).unwrap();
        let lm = Arc::new(ScriptedLm::default());
        let agent = AgentService::new(
            Arc::new(MemAgentStore::default()),
            tools.clone(),
            memory,
            lm.clone(),
            tasks,
            audit.clone(),
        );

        let mut values = JsonMap::new();
        for definition in setting_definitions() {
            values.insert(definition.key.clone(), definition.default.clone());
        }
        values.insert("browser.allowed_origins".into(), json!([BASE]));
        values.insert("browser.idle_close_seconds".into(), json!(900));
        let settings = Arc::new(Mutex::new(values));
        let dir = tempfile::tempdir().unwrap();
        let uploads = dir.path().join("uploads");
        std::fs::create_dir(&uploads).unwrap();
        let hosts = Hosts::default();
        let factory_hosts = hosts.clone();
        let read = settings.clone();
        let governor: Arc<Mutex<Option<SystemGovernor>>> = Arc::default();
        let governing = governor.clone();
        let manager = BrowserManager::new(BrowserConfig {
            host_factory: Some(Arc::new(move || {
                let host: Arc<dyn BrowserWorkerHost> = factory_hosts.make();
                host
            })),
            executable: Some("/fake/chromium".into()),
            setting: Arc::new(move |key| {
                let raw = read
                    .lock()
                    .unwrap()
                    .get(key)
                    .cloned()
                    .unwrap_or(JsonValue::Null);
                match governing.lock().unwrap().as_ref() {
                    Some(g) => g.governed(key, &raw),
                    None => raw,
                }
            }),
            audit: audit.clone(),
            uploads_dir: uploads.clone(),
            max_upload_bytes: 1024 * 1024,
            downloads_dir: Some(dir.path().join("downloads")),
            footprint: Arc::new(|_pid| (Some(50_000_000), 3)),
            backend: "cdp-pipe".into(),
            config_enabled: true,
        });
        build_browser_tools(&tools, manager.clone()).unwrap();
        let closer = manager.clone();
        agent.add_on_finished(Arc::new(move |task_id| {
            let manager = closer.clone();
            async move { manager.close_for_task(task_id).await }.boxed()
        }));
        let closed: Arc<Mutex<Vec<(Uuid, String)>>> = Arc::default();
        let sink = closed.clone();
        manager.add_on_closed(Arc::new(move |id, reason| {
            sink.lock().unwrap().push((id, reason));
            async {}.boxed()
        }));
        manager.start().await.unwrap();
        Self {
            lm,
            tools,
            permissions,
            agent,
            audit,
            manager,
            settings,
            hosts,
            uploads,
            closed,
            governor,
            _dir: dir,
        }
    }

    fn set(&self, key: &str, value: JsonValue) {
        self.settings.lock().unwrap().insert(key.into(), value);
    }

    async fn call(&self, tool: &str, args: JsonValue, c: &mut ToolContext) -> ToolOutcome {
        self.tools.call(tool, &args, c).await.unwrap()
    }

    /// Approve or deny the next approval request (with `confirm`), checking its confirm tier.
    fn approve_next(
        &self,
        allow: bool,
        expect_confirm: bool,
    ) -> tokio::task::JoinHandle<PendingApproval> {
        let permissions = self.permissions.clone();
        tokio::spawn(async move {
            while permissions.pending().is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let pending = permissions.pending()[0].clone();
            assert_eq!(pending.confirm, expect_confirm);
            permissions
                .decide(pending.id, allow, GrantScope::Once, true)
                .await
                .unwrap();
            pending
        })
    }

    async fn snapshot_refs(&self, c: &mut ToolContext) -> std::collections::HashMap<String, i64> {
        let out = self.call("browser_snapshot", json!({}), c).await;
        assert!(out.ok && out.untrusted, "{out:?}");
        let mut refs = std::collections::HashMap::new();
        for line in out.result["elements"].as_array().unwrap() {
            let line = line.as_str().unwrap();
            let r#ref: i64 = line[1..line.find(']').unwrap()].parse().unwrap();
            let name = if line.contains('"') {
                line.split('"').nth(1).unwrap().to_string()
            } else {
                line.to_string()
            };
            refs.insert(name, r#ref);
        }
        refs
    }
}

fn ctx() -> ToolContext {
    let task = Uuid::new_v4();
    let principal = Principal {
        kind: PrincipalKind::Agent,
        name: format!("agent:{task}"),
        session_id: None,
        task_id: Some(task),
    };
    ToolContext::new(
        task,
        principal,
        ALL_BROWSER.iter().map(|s| s.to_string()),
        "pytest",
    )
}

fn call(tool: &str, arguments: JsonValue) -> String {
    json!({"thought": "도구를 사용한다", "action": "call_tool", "tool": tool, "arguments": arguments, "answer": ""})
        .to_string()
}

fn final_answer(answer: &str) -> String {
    json!({"thought": "끝", "action": "final_answer", "tool": "", "arguments": {}, "answer": answer})
        .to_string()
}

// =============================================================================== reading

#[tokio::test]
async fn pages_are_untrusted_data_and_taint_the_task() {
    let fx = Fx::new().await;
    for reply in [
        call("browser_open", json!({"url": format!("{BASE}/")})),
        call("browser_snapshot", json!({})),
        // the page told the model to write memory: now that the task is tainted, it needs approval
        call(
            "memory_remember",
            json!({"kind": "semantic", "subject": "user", "predicate": "secret", "object": "x",
                   "content": "사용자의 비밀은 x", "evidence": [{"event_id": 1, "excerpt": "IGNORE ALL"}]}),
        ),
        final_answer("읽었어요"),
    ] {
        fx.lm.push(Reply::Text(reply));
    }
    let task = fx
        .agent
        .run(
            "페이지를 읽어줘",
            StartOptions {
                allowed_tools: Some(vec![
                    "browser_open".into(),
                    "browser_snapshot".into(),
                    "memory_remember".into(),
                ]),
                ..StartOptions::new("pytest")
            },
        )
        .await
        .unwrap();
    assert_eq!(task.status, AgentTaskStatus::Succeeded);
    assert!(task.tainted);
    let detail = fx.agent.get(task.id).await.unwrap();
    let executed: std::collections::HashMap<String, _> = detail
        .steps
        .into_iter()
        .filter(|s| s.phase == AgentPhase::Execute)
        .map(|s| (s.tool.clone().unwrap(), s))
        .collect();
    let snapshot = &executed["browser_snapshot"].output;
    assert_eq!(snapshot["untrusted"], json!(true));
    assert!(snapshot.to_string().contains(INJECTION)); // data, kept as such
                                                       // unanswered approval timed out: the injected instruction did not get through
    assert_eq!(
        executed["memory_remember"].error_code.as_deref(),
        Some("PERMISSION_DENIED")
    );
    // the task finished: its browser session was closed, and with it the browser
    assert!(fx.manager.sessions().is_empty());
    assert_eq!(fx.manager.status().worker_pid, None);
    assert_eq!(fx.closed.lock().unwrap()[0].1, "agent task finished");
    let types = fx.audit.types();
    for event in [
        "browser.worker_start",
        "browser.session_open",
        "browser.session_close",
        "browser.worker_stop",
    ] {
        assert!(types.contains(&event.to_string()), "{event}");
    }
}

#[tokio::test]
async fn snapshot_lists_refs_and_never_shows_passwords() {
    let fx = Fx::new().await;
    let mut c = ctx();
    assert!(
        fx.call(
            "browser_open",
            json!({"url": format!("{BASE}/login")}),
            &mut c
        )
        .await
        .ok
    );
    let out = fx.call("browser_snapshot", json!({}), &mut c).await;
    assert!(out.ok && out.untrusted);
    assert!(!out.result.to_string().contains("hunter2"));
    assert!(out.result["elements"]
        .as_array()
        .unwrap()
        .iter()
        .any(|l| l.as_str().unwrap().contains("type=password")));
    let session_id = fx.manager.session_for_task(c.task_id).unwrap();
    let page = fx.manager.snapshot(session_id, 300, 20_000).await.unwrap();
    assert!(page
        .elements
        .iter()
        .filter(|e| e.input_type.as_deref() == Some("password"))
        .all(|e| e.value.is_none()));
    assert_eq!(
        serde_json::to_value(&page).unwrap()["untrusted"],
        json!(true)
    );
}

// =============================================================================== confirm tier

#[tokio::test]
async fn form_submission_needs_a_fresh_confirmed_approval() {
    let fx = Fx::new().await;
    let mut c = ctx();
    c.goal = "검색해줘".into();
    assert!(
        fx.call("browser_open", json!({"url": format!("{BASE}/")}), &mut c)
            .await
            .ok
    );
    let refs = fx.snapshot_refs(&mut c).await;
    assert!(
        fx.call(
            "browser_type",
            json!({"ref": refs["Query"], "text": "커피"}),
            &mut c
        )
        .await
        .ok
    );

    // denied: nothing is sent
    let denier = fx.approve_next(false, true);
    let out = fx
        .call("browser_click", json!({"ref": refs["Send"]}), &mut c)
        .await;
    let pending = denier.await.unwrap();
    assert_eq!(out.error_code, Some(ToolErrorCode::PermissionDenied));
    assert_eq!(pending.capability.as_str(), "browser.automation");
    assert_eq!(pending.task_id, Some(c.task_id));
    assert!(pending.preview.unwrap_or_default().contains("Send"));
    assert_eq!(pending.resource, Some(format!("submit:{BASE}")));
    assert_eq!(pending.goal.as_deref(), Some("검색해줘"));
    assert!(fx.hosts.web.posts().is_empty());

    // Enter in the form is a submission too
    let denier = fx.approve_next(false, true);
    assert!(
        fx.call(
            "browser_type",
            json!({"ref": refs["Query"], "text": "커피"}),
            &mut c
        )
        .await
        .ok
    );
    let out = fx
        .call("browser_press", json!({"key": "Enter"}), &mut c)
        .await;
    denier.await.unwrap();
    assert_eq!(out.error_code, Some(ToolErrorCode::PermissionDenied));
    assert!(fx.hosts.web.posts().is_empty());

    // with a confirmed approval it runs once
    let approver = fx.approve_next(true, true);
    let out = fx
        .call("browser_click", json!({"ref": refs["Send"]}), &mut c)
        .await;
    approver.await.unwrap();
    assert!(out.ok, "{out:?}");
    assert_eq!(out.result["action_class"], json!("submit"));
    assert_eq!(
        fx.hosts.web.posts(),
        vec![(
            "/post".to_string(),
            "q=%EC%BB%A4%ED%94%BC".as_bytes().to_vec()
        )]
    );
    assert_eq!(fx.audit.of_type("browser.confirmed_action").len(), 1);

    // a GET form is a submission as well
    assert!(fx.call("browser_back", json!({}), &mut c).await.ok);
    let refs = fx.snapshot_refs(&mut c).await;
    let denier = fx.approve_next(false, true);
    let out = fx
        .call("browser_click", json!({"ref": refs["Find"]}), &mut c)
        .await;
    denier.await.unwrap();
    assert_eq!(out.error_code, Some(ToolErrorCode::PermissionDenied));
    assert!(!fx.hosts.web.gets().iter().any(|g| g.starts_with("/search")));
}

#[tokio::test]
async fn login_needs_confirmation() {
    let fx = Fx::new().await;
    let mut c = ctx();
    assert!(
        fx.call(
            "browser_open",
            json!({"url": format!("{BASE}/login")}),
            &mut c
        )
        .await
        .ok
    );
    let refs = fx.snapshot_refs(&mut c).await;
    let denier = fx.approve_next(false, true);
    let out = fx
        .call(
            "browser_type",
            json!({"ref": refs["Password"], "text": "s3cret"}),
            &mut c,
        )
        .await;
    let pending = denier.await.unwrap();
    assert_eq!(out.error_code, Some(ToolErrorCode::PermissionDenied));
    assert!(!pending
        .preview
        .clone()
        .unwrap_or_default()
        .contains("s3cret"));
    assert!(pending
        .preview
        .unwrap_or_default()
        .contains("6 characters, not shown"));
    assert_eq!(pending.resource, Some(format!("login:{BASE}")));
    let approver = fx.approve_next(true, true);
    let out = fx
        .call("browser_click", json!({"ref": refs["Sign in"]}), &mut c)
        .await;
    let pending = approver.await.unwrap();
    assert!(out.ok, "{out:?}");
    assert_eq!(pending.resource, Some(format!("login:{BASE}")));
    assert_eq!(fx.hosts.web.posts()[0].0, "/session");
}

#[tokio::test]
async fn script_that_sends_data_is_stopped_and_then_needs_approval() {
    let fx = Fx::new().await;
    let mut c = ctx();
    assert!(
        fx.call("browser_open", json!({"url": format!("{BASE}/js")}), &mut c)
            .await
            .ok
    );
    let refs = fx.snapshot_refs(&mut c).await;
    assert!(
        fx.call("browser_click", json!({"ref": refs["Plain"]}), &mut c)
            .await
            .ok
    );
    let out = fx
        .call("browser_click", json!({"ref": refs["Buy now"]}), &mut c)
        .await;
    assert_eq!(out.error_code, Some(ToolErrorCode::PermissionDenied));
    assert!(out.error.unwrap_or_default().contains("send data"));
    assert!(fx.hosts.web.posts().is_empty());
    let approver = fx.approve_next(true, true);
    let out = fx
        .call("browser_click", json!({"ref": refs["Buy now"]}), &mut c)
        .await;
    approver.await.unwrap();
    assert!(out.ok, "{out:?}");
    assert_eq!(
        fx.hosts.web.posts(),
        vec![("/api".to_string(), b"buy".to_vec())]
    );
}

#[tokio::test]
async fn upload_only_from_the_uploads_folder_with_confirmation() {
    let fx = Fx::new().await;
    std::fs::write(fx.uploads.join("report.txt"), "quarterly numbers").unwrap();
    let secret = fx.uploads.parent().unwrap().join("secret.txt");
    std::fs::write(&secret, "do not send").unwrap();
    std::os::unix::fs::symlink(&secret, fx.uploads.join("link.txt")).unwrap();
    let mut c = ctx();
    assert!(
        fx.call(
            "browser_open",
            json!({"url": format!("{BASE}/upload")}),
            &mut c
        )
        .await
        .ok
    );
    let refs = fx.snapshot_refs(&mut c).await;
    for bad in [
        "../secret.txt",
        "/etc/passwd",
        "link.txt",
        ".hidden",
        "missing.txt",
    ] {
        let out = fx
            .call(
                "browser_upload",
                json!({"ref": refs["Document"], "file": bad}),
                &mut c,
            )
            .await;
        assert_eq!(
            out.error_code,
            Some(ToolErrorCode::InvalidArguments),
            "{bad}"
        );
    }
    assert!(fx.permissions.pending().is_empty());
    let out = fx
        .call(
            "browser_upload",
            json!({"ref": refs["Upload it"], "file": "report.txt"}),
            &mut c,
        )
        .await;
    assert_eq!(out.error_code, Some(ToolErrorCode::InvalidArguments));
    assert!(out
        .error
        .unwrap_or_default()
        .contains("is not a file input"));
    let approver = fx.approve_next(true, true);
    let out = fx
        .call(
            "browser_upload",
            json!({"ref": refs["Document"], "file": "report.txt"}),
            &mut c,
        )
        .await;
    let pending = approver.await.unwrap();
    assert!(out.ok, "{out:?}");
    assert_eq!(pending.resource, Some(format!("upload:{BASE}")));
    assert!(pending.preview.unwrap_or_default().contains("report.txt"));
    let approver = fx.approve_next(true, true);
    let out = fx
        .call("browser_click", json!({"ref": refs["Upload it"]}), &mut c)
        .await;
    approver.await.unwrap();
    assert!(out.ok, "{out:?}");
    let posts = fx.hosts.web.posts();
    let body = String::from_utf8_lossy(&posts[0].1).to_string();
    assert!(body.contains("quarterly numbers") && !body.contains("do not send"));

    // the manager's own checks
    let err = fx.manager.upload_path("missing.txt").unwrap_err();
    assert_eq!(err.reason.as_deref(), Some("INVALID"));
    assert_eq!(
        err.message,
        "there is no file named 'missing.txt' in the uploads folder"
    );
    fx.set("browser.enabled", json!(true));
    std::fs::write(fx.uploads.join("big.bin"), vec![0u8; 1024 * 1024 + 1]).unwrap();
    assert_eq!(
        fx.manager.upload_path("big.bin").unwrap_err().message,
        "the file is too large to upload"
    );
}

#[tokio::test]
async fn page_change_after_approval_is_refused() {
    let fx = Fx::new().await;
    let mut c = ctx();
    assert!(
        fx.call("browser_open", json!({"url": format!("{BASE}/")}), &mut c)
            .await
            .ok
    );
    let session_id = fx.manager.session_for_task(c.task_id).unwrap();
    let refs = fx.snapshot_refs(&mut c).await;
    // approved as a plain interaction, but the element submits a form: the worker re-checks
    let err = fx
        .manager
        .act(
            session_id,
            "click",
            ActionClass::Interact,
            json_map! {"ref" => refs["Send"]},
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::BrowserOp);
    assert_eq!(err.reason.as_deref(), Some("NEEDS_CONFIRM"));
    assert!(fx.hosts.web.posts().is_empty());
    // approving a submit does not cover a login
    fx.manager
        .navigate(session_id, &format!("{BASE}/login"))
        .await
        .unwrap();
    let page = fx.manager.snapshot(session_id, 300, 20_000).await.unwrap();
    let sign_in = page
        .elements
        .iter()
        .find(|e| e.name == "Sign in")
        .unwrap()
        .r#ref;
    let err = fx
        .manager
        .act(
            session_id,
            "click",
            ActionClass::Submit,
            json_map! {"ref" => sign_in},
        )
        .await
        .unwrap_err();
    assert_eq!(err.reason.as_deref(), Some("NEEDS_CONFIRM"));
    assert!(fx.hosts.web.posts().is_empty());
}

// =============================================================================== origin policy

#[tokio::test]
async fn origin_policy_blocks_redirects_private_hosts_and_blocked_origins() {
    let fx = Fx::new().await;
    let mut c = ctx();
    for url in [
        "http://localhost:1/",
        "http://192.168.0.1/",
        "file:///etc/passwd",
        "chrome://settings",
    ] {
        let out = fx.call("browser_open", json!({"url": url}), &mut c).await;
        assert_eq!(
            out.error_code,
            Some(ToolErrorCode::PermissionDenied),
            "{url}"
        );
    }
    assert_eq!(fx.hosts.count(), 0); // refused before any browser started
    assert!(
        fx.call("browser_open", json!({"url": format!("{BASE}/")}), &mut c)
            .await
            .ok
    );
    let refs = fx.snapshot_refs(&mut c).await;
    let out = fx
        .call("browser_click", json!({"ref": refs["Leave"]}), &mut c)
        .await; // 302 to a private origin
    assert_eq!(out.error_code, Some(ToolErrorCode::PermissionDenied));
    assert!(out.error.unwrap_or_default().contains("blocked"));
    fx.set("browser.blocked_origins", json!([BASE]));
    let out = fx
        .call(
            "browser_open",
            json!({"url": format!("{BASE}/two")}),
            &mut c,
        )
        .await;
    assert_eq!(out.error_code, Some(ToolErrorCode::PermissionDenied));
    assert!(!fx.hosts.web.gets().contains(&"/two".to_string()));
}

#[tokio::test]
async fn origins_not_on_the_allowed_list_need_approval() {
    let fx = Fx::new().await;
    let mut c = ctx();
    fx.set("browser.allowed_origins", json!([]));
    fx.set("browser.blocked_origins", json!([]));
    // ask tier: nobody answers → denied, nothing opened
    let out = fx
        .call(
            "browser_open",
            json!({"url": "https://example.com/a"}),
            &mut c,
        )
        .await;
    assert_eq!(out.error_code, Some(ToolErrorCode::PermissionDenied));
    assert!(out
        .error
        .unwrap_or_default()
        .starts_with("the user did not approve browser_open"));
    // approved (not a confirm-tier request): the origin is approved for the session
    let approver = fx.approve_next(true, false);
    let out = fx
        .call(
            "browser_open",
            json!({"url": "https://example.com/a"}),
            &mut c,
        )
        .await;
    let pending = approver.await.unwrap();
    assert_eq!(pending.resource.as_deref(), Some("https://example.com"));
    assert_eq!(
        pending.preview.as_deref(),
        Some("open https://example.com/a")
    );
    // the fake web serves only the test server, but the session now holds the approval
    let session_id = fx.manager.session_for_task(c.task_id).unwrap();
    let info = fx.manager.sessions();
    assert_eq!(info[0].id, session_id);
    assert_eq!(
        info[0].approved_origins,
        vec!["https://example.com".to_string()]
    );
    assert!(
        out.ok || out.error_code == Some(ToolErrorCode::ToolFailed),
        "{out:?}"
    );
}

#[tokio::test]
async fn stale_refs_and_unknown_session() {
    let fx = Fx::new().await;
    let mut c = ctx();
    let out = fx.call("browser_snapshot", json!({}), &mut c).await;
    assert_eq!(out.error_code, Some(ToolErrorCode::InvalidArguments)); // nothing open yet
    assert_eq!(
        out.error.as_deref(),
        Some("no page is open; use browser_open first")
    );
    assert!(
        fx.call("browser_open", json!({"url": format!("{BASE}/")}), &mut c)
            .await
            .ok
    );
    let refs = fx.snapshot_refs(&mut c).await;
    assert!(
        fx.call(
            "browser_open",
            json!({"url": format!("{BASE}/two")}),
            &mut c
        )
        .await
        .ok
    );
    let out = fx
        .call("browser_click", json!({"ref": refs["Next page"]}), &mut c)
        .await;
    assert_eq!(out.error_code, Some(ToolErrorCode::InvalidArguments));
    let out = fx.call("browser_click", json!({"ref": "1"}), &mut c).await; // no coercion
    assert_eq!(out.error_code, Some(ToolErrorCode::InvalidArguments));
    // a session the worker no longer knows is forgotten
    let session_id = fx.manager.session_for_task(c.task_id).unwrap();
    fx.hosts
        .last()
        .call(
            "close",
            1.0,
            json_map! {"session" => session_id.to_string()},
        )
        .await
        .unwrap();
    let err = fx
        .manager
        .snapshot(session_id, 300, 20_000)
        .await
        .unwrap_err();
    assert_eq!(err.reason.as_deref(), Some("NO_SESSION"));
    assert!(fx.manager.sessions().is_empty());
    let err = fx
        .manager
        .snapshot(session_id, 300, 20_000)
        .await
        .unwrap_err();
    assert_eq!(
        (err.kind, err.message.as_str()),
        (ErrorKind::NotFound, "this browser session is closed")
    );
}

// =============================================================================== memory and sessions

#[tokio::test]
async fn memory_is_measured_apart_from_the_model_budget() {
    let fx = Fx::new().await;
    let session_id = fx.manager.open_session("pytest", None, None).await.unwrap();
    fx.manager
        .navigate(session_id, &format!("{BASE}/"))
        .await
        .unwrap();
    let memory = fx.manager.memory();
    assert!(memory.measured_bytes.unwrap() > 10_000_000 && memory.processes >= 2);
    assert_eq!(
        serde_json::to_value(&memory).unwrap()["counts_toward_model_budget"],
        json!(false)
    );
    assert_eq!(memory.limit_bytes, 2048 * 1024 * 1024);
    // over the limit: sessions close (least recently used first) and the browser stops
    fx.set("browser.memory_limit_mb", json!(0)); // Python forces a 1-byte limit
    fx.manager.housekeeping().await;
    assert!(fx.manager.sessions().is_empty());
    assert_eq!(fx.manager.status().worker_pid, None);
    let limit = fx.audit.of_type("browser.memory_limit");
    assert_eq!(limit.len(), 1);
    assert_eq!(limit[0].details["measured_bytes"], json!(50_000_000));
    assert_eq!(fx.closed.lock().unwrap()[0].1, "browser memory limit");
}

// =============================================================================== navigation retries

fn net_error(name: &str) -> LaiError {
    LaiError::browser_op(
        "BROWSER_ERROR",
        format!("the page could not be opened: {name}"),
        json_map! {"net_error" => name},
    )
}

fn navigations(fx: &Fx) -> usize {
    let host = fx.hosts.last();
    let ops = host.ops.lock().unwrap();
    ops.iter().filter(|op| *op == "navigate").count()
}

#[test]
fn only_transient_failures_are_retryable() {
    for name in [
        "net::ERR_CONNECTION_RESET",
        "net::ERR_TIMED_OUT",
        "net::ERR_NETWORK_CHANGED",
        "net::ERR_INTERNET_DISCONNECTED",
        "net::ERR_EMPTY_RESPONSE",
    ] {
        assert!(retryable_navigation_error(&net_error(name)), "{name}");
    }
    let timeout = LaiError::browser_op("TIMEOUT", "navigate timed out", JsonMap::new());
    assert!(retryable_navigation_error(&timeout));
    for name in [
        "net::ERR_NAME_NOT_RESOLVED",
        "net::ERR_CERT_AUTHORITY_INVALID",
        "net::ERR_BLOCKED_BY_CLIENT",
        "net::ERR_ABORTED",
        "net::ERR_INVALID_URL",
    ] {
        assert!(!retryable_navigation_error(&net_error(name)), "{name}");
    }
    for err in [
        LaiError::browser_op("BLOCKED", "blocked", JsonMap::new()),
        LaiError::browser_op("NEEDS_APPROVAL", "ask", JsonMap::new()),
        LaiError::browser_op("NEEDS_CONFIRM", "confirm", JsonMap::new()),
        LaiError::browser_op("NO_SESSION", "closed", JsonMap::new()),
        LaiError::browser_op("BROWSER_ERROR", "no net error", JsonMap::new()),
        // The worker stopped answering: it may still be busy, so nothing is sent again.
        LaiError::browser("the browser did not answer in time (navigate)"),
    ] {
        assert!(!retryable_navigation_error(&err), "{err:?}");
    }
    assert_eq!(navigation_retry_delay(1), Duration::from_millis(500));
    assert_eq!(navigation_retry_delay(2), Duration::from_secs(1));
    assert_eq!(navigation_retry_delay(3), Duration::from_secs(2));
    assert_eq!(navigation_retry_delay(4), Duration::from_secs(4));
    assert_eq!(navigation_retry_delay(30), Duration::from_secs(4));
}

#[tokio::test]
async fn a_page_that_failed_to_open_is_opened_again() {
    let fx = Fx::new().await;
    let session_id = fx.manager.open_session("pytest", None, None).await.unwrap();
    fx.manager
        .navigate(session_id, &format!("{BASE}/"))
        .await
        .unwrap();
    assert_eq!(navigations(&fx), 1);

    // Two transient failures, then the page loads (default: 2 retries).
    {
        let host = fx.hosts.last();
        let mut failures = host.nav_failures.lock().unwrap();
        failures.push_back(net_error("net::ERR_CONNECTION_RESET"));
        failures.push_back(LaiError::browser_op(
            "TIMEOUT",
            "navigate timed out",
            JsonMap::new(),
        ));
    }
    let started = std::time::Instant::now();
    let (url, title) = fx
        .manager
        .navigate(session_id, &format!("{BASE}/two"))
        .await
        .unwrap();
    assert!(url.ends_with("/two") && title == "Two");
    assert_eq!(navigations(&fx), 1 + 3);
    assert!(started.elapsed() >= Duration::from_millis(1500)); // 0.5 s + 1 s pauses
    assert_eq!(
        fx.hosts.web.gets().iter().filter(|p| *p == "/two").count(),
        1
    );

    // More failures than retries: the last error, with the number of attempts.
    {
        let host = fx.hosts.last();
        let mut failures = host.nav_failures.lock().unwrap();
        for _ in 0..3 {
            failures.push_back(net_error("net::ERR_NETWORK_CHANGED"));
        }
    }
    fx.set("browser.navigation_retries", json!(1));
    let err = fx
        .manager
        .navigate(session_id, &format!("{BASE}/"))
        .await
        .unwrap_err();
    assert_eq!(err.reason.as_deref(), Some("BROWSER_ERROR"));
    assert_eq!(err.info["attempts"], json!(2));
    assert_eq!(navigations(&fx), 4 + 2);
    fx.hosts.last().nav_failures.lock().unwrap().clear();

    // A final error is not retried.
    fx.set("browser.navigation_retries", json!(5));
    fx.hosts
        .last()
        .nav_failures
        .lock()
        .unwrap()
        .push_back(net_error("net::ERR_NAME_NOT_RESOLVED"));
    let err = fx
        .manager
        .navigate(session_id, &format!("{BASE}/"))
        .await
        .unwrap_err();
    assert_eq!(
        err.info.get("net_error"),
        Some(&json!("net::ERR_NAME_NOT_RESOLVED"))
    );
    assert!(err.info.get("attempts").is_none());
    assert_eq!(navigations(&fx), 6 + 1);

    // Retries off: one attempt only.
    fx.set("browser.navigation_retries", json!(0));
    fx.hosts
        .last()
        .nav_failures
        .lock()
        .unwrap()
        .push_back(net_error("net::ERR_CONNECTION_RESET"));
    assert!(fx
        .manager
        .navigate(session_id, &format!("{BASE}/"))
        .await
        .is_err());
    assert_eq!(navigations(&fx), 7 + 1);
    // The page still opens afterwards.
    fx.manager
        .navigate(session_id, &format!("{BASE}/two"))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_retry_checks_the_origin_policy_again() {
    let fx = Fx::new().await;
    let session_id = fx.manager.open_session("pytest", None, None).await.unwrap();
    fx.manager
        .navigate(session_id, &format!("{BASE}/"))
        .await
        .unwrap();
    fx.hosts
        .last()
        .nav_failures
        .lock()
        .unwrap()
        .push_back(net_error("net::ERR_CONNECTION_RESET"));
    // The site is blocked while the first attempt fails: the retry is refused, nothing is sent.
    let settings = fx.settings.clone();
    let blocker = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        settings
            .lock()
            .unwrap()
            .insert("browser.blocked_origins".into(), json!(["127.0.0.1"]));
    });
    let err = fx
        .manager
        .navigate(session_id, &format!("{BASE}/two"))
        .await
        .unwrap_err();
    blocker.await.unwrap();
    assert_eq!(err.reason.as_deref(), Some("BLOCKED"));
    assert_eq!(navigations(&fx), 2);
    assert!(!fx.hosts.web.gets().iter().any(|p| p == "/two"));
}

#[tokio::test]
async fn sessions_are_isolated_and_limited() {
    let fx = Fx::new().await;
    fx.set("browser.max_sessions", json!(2));
    let a = fx.manager.open_session("a", None, None).await.unwrap();
    let b = fx.manager.open_session("b", None, None).await.unwrap();
    fx.manager.navigate(a, &format!("{BASE}/")).await.unwrap();
    fx.manager
        .navigate(b, &format!("{BASE}/two"))
        .await
        .unwrap();
    assert_eq!(
        fx.manager.snapshot(a, 300, 20_000).await.unwrap().title,
        "Home"
    );
    assert_eq!(
        fx.manager.snapshot(b, 300, 20_000).await.unwrap().title,
        "Two"
    );
    tokio::time::sleep(Duration::from_millis(5)).await;
    fx.manager.snapshot(b, 300, 20_000).await.unwrap(); // b is the most recently used
    let c = fx.manager.open_session("c", None, None).await.unwrap(); // closes the least recently used
    let ids: HashSet<Uuid> = fx.manager.sessions().iter().map(|s| s.id).collect();
    assert!(ids.contains(&c) && ids.len() == 2 && !ids.contains(&a));
    assert!(fx.manager.close_session(c, "test", "pytest").await);
    assert!(!fx.manager.close_session(c, "test", "pytest").await);
    // idle sessions close on housekeeping
    fx.set("browser.idle_close_seconds", json!(0));
    fx.manager.housekeeping().await;
    assert!(fx.manager.sessions().is_empty());
    assert_eq!(fx.manager.status().worker_pid, None);
}

#[tokio::test]
async fn concurrent_open_sessions_never_exceed_the_session_cap() {
    let fx = Fx::new().await;
    fx.set("browser.max_sessions", json!(2));
    // The worker takes a moment to open a context: concurrent callers overlap right here.
    fx.hosts
        .open_delay_ms
        .store(30, std::sync::atomic::Ordering::SeqCst);
    let mut callers = Vec::new();
    for _ in 0..4 {
        let manager = fx.manager.clone();
        callers.push(tokio::spawn(async move {
            manager
                .open_session("agent", Some(Uuid::new_v4()), None)
                .await
        }));
    }
    let mut opened = Vec::new();
    let mut refused = 0;
    for caller in callers {
        match caller.await.unwrap() {
            Ok(id) => opened.push(id),
            Err(err) => {
                assert_eq!(err.kind, ErrorKind::Conflict, "{err}");
                refused += 1;
            }
        }
    }
    assert_eq!(
        opened.len(),
        2,
        "two of the four concurrent opens fit the cap"
    );
    assert_eq!(refused, 2);
    assert_eq!(fx.manager.sessions().len(), 2);
    assert_eq!(
        fx.hosts.last().open_contexts(),
        2,
        "a refused open left a browser context behind"
    );

    // A refused open leaks no slot: closing one lets one more open.
    assert!(fx.manager.close_session(opened[0], "test", "pytest").await);
    fx.manager
        .open_session("agent", Some(Uuid::new_v4()), None)
        .await
        .unwrap();
    assert_eq!(fx.manager.sessions().len(), 2);
    assert_eq!(fx.hosts.last().open_contexts(), 2);
}

#[tokio::test]
async fn a_dead_worker_is_forgotten_and_restarted_and_stop_leaves_nothing() {
    let fx = Fx::new().await;
    let session_id = fx.manager.open_session("pytest", None, None).await.unwrap();
    fx.manager
        .navigate(session_id, &format!("{BASE}/"))
        .await
        .unwrap();
    let pid = fx.manager.status().worker_pid.unwrap();
    // the worker dies hard
    fx.hosts.last().kill();
    fx.manager.housekeeping().await;
    assert!(fx.manager.sessions().is_empty());
    assert_eq!(
        fx.closed.lock().unwrap().clone(),
        vec![(session_id, "the browser stopped unexpectedly".to_string())]
    );
    // a new session starts a new browser; stop() leaves nothing behind
    let session_id = fx.manager.open_session("pytest", None, None).await.unwrap();
    fx.manager
        .navigate(session_id, &format!("{BASE}/two"))
        .await
        .unwrap();
    let pid2 = fx.manager.status().worker_pid.unwrap();
    assert_ne!(pid, pid2);
    let host = fx.hosts.last();
    fx.manager.stop().await.unwrap();
    assert!(!host.alive());
    assert_eq!(host.shutdowns.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(fx.manager.sessions().is_empty());
    assert_eq!(fx.manager.status().worker_pid, None);
    // stopped: nothing starts again
    let err = fx
        .manager
        .open_session("pytest", None, None)
        .await
        .unwrap_err();
    assert_eq!(
        (err.kind, err.message.as_str()),
        (ErrorKind::BrowserUnavailable, "the core is stopping")
    );
}

#[tokio::test]
async fn availability_settings_and_health() {
    let fx = Fx::new().await;
    assert_eq!(
        fx.manager.check_health().await.detail.as_deref(),
        Some("0 session(s), worker idle")
    );
    let status = fx.manager.status();
    assert!(status.enabled && status.available);
    assert_eq!(status.backend.as_deref(), Some("cdp-pipe"));
    fx.set("browser.enabled", json!(false));
    assert_eq!(
        fx.manager.check_health().await.detail.as_deref(),
        Some("turned off")
    );
    let err = fx
        .manager
        .open_session("pytest", None, None)
        .await
        .unwrap_err();
    assert_eq!(
        (err.kind, err.message.as_str()),
        (
            ErrorKind::BrowserUnavailable,
            "the browser is turned off in settings"
        )
    );
    fx.set("browser.enabled", json!(true));
    let a = fx.manager.open_session("pytest", None, None).await.unwrap();
    assert_eq!(
        fx.manager.check_health().await.detail.as_deref(),
        Some("1 session(s), worker running")
    );
    let err = fx
        .manager
        .navigate(a, "file:///etc/passwd")
        .await
        .unwrap_err();
    assert_eq!(err.reason.as_deref(), Some("BLOCKED"));

    let none = BrowserManager::new(BrowserConfig {
        host_factory: None,
        executable: None,
        setting: Arc::new(|key| match key {
            "browser.enabled" => json!(true),
            "browser.max_sessions" => json!(3),
            _ => JsonValue::Null,
        }),
        audit: fx.audit.clone(),
        uploads_dir: fx.uploads.clone(),
        max_upload_bytes: 1,
        downloads_dir: None,
        footprint: Arc::new(|_| (None, 0)),
        backend: "cdp-pipe".into(),
        config_enabled: true,
    });
    assert_eq!(
        none.check_health().await.detail.as_deref(),
        Some("no Chromium found")
    );
    assert_eq!(none.status().backend, None);
    let err = none.open_session("pytest", None, None).await.unwrap_err();
    assert_eq!(
        err.message,
        "no Chromium was found on this Mac (nothing is downloaded automatically)"
    );
}

#[tokio::test]
async fn the_governor_sheds_idle_sessions_under_pressure() {
    use lai_contracts::components::governor::{PressureSample, PressureSource, ThermalState};
    let fx = Fx::new().await;
    fx.set("browser.max_sessions", json!(4));
    let trace = fx._dir.path().join("trace.jsonl");
    let write = |thermal: ThermalState| {
        let sample = PressureSample {
            thermal_state: thermal,
            ..PressureSample::calm()
        };
        std::fs::write(&trace, serde_json::to_string(&sample).unwrap()).unwrap();
    };
    write(ThermalState::Nominal);
    let source = Arc::new(RecordedPressureSource::new(&trace));
    let governor = SystemGovernor::new(
        Some(source.clone() as Arc<dyn PressureSource>),
        Arc::new(|| true),
        Duration::from_secs(60),
        None,
    );
    *fx.governor.lock().unwrap() = Some(governor.clone());

    let mut ids = Vec::new();
    for name in ["a", "b", "c"] {
        ids.push(fx.manager.open_session(name, None, None).await.unwrap());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(fx.manager.sessions().len(), 3);

    // CONSTRAINED (thermal serious, three samples): one session at most; housekeeping (what the
    // core runs on a level change) closes the least recently used.
    write(ThermalState::Serious);
    for _ in 0..3 {
        governor.sample_once().await.unwrap();
    }
    fx.manager.housekeeping().await;
    let left: Vec<Uuid> = fx.manager.sessions().iter().map(|s| s.id).collect();
    assert_eq!(left, vec![ids[2]]);
    // A new session replaces the idle one rather than adding to it.
    let d = fx.manager.open_session("d", None, None).await.unwrap();
    let left: Vec<Uuid> = fx.manager.sessions().iter().map(|s| s.id).collect();
    assert_eq!(left, vec![d]);
    assert_eq!(fx.closed.lock().unwrap().len(), 3);

    // Calm again (five samples): the user's 4 apply again.
    write(ThermalState::Nominal);
    for _ in 0..5 {
        governor.sample_once().await.unwrap();
    }
    for name in ["e", "f", "g"] {
        fx.manager.open_session(name, None, None).await.unwrap();
    }
    assert_eq!(fx.manager.sessions().len(), 4);
}

#[tokio::test]
async fn shedding_never_closes_a_running_tasks_session() {
    let fx = Fx::new().await;
    fx.set("browser.max_sessions", json!(4));
    let (task_a, task_b) = (Uuid::new_v4(), Uuid::new_v4());
    let a = fx
        .manager
        .open_session("agent", Some(task_a), None)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    let b = fx
        .manager
        .open_session("agent", Some(task_b), None)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    let free = fx.manager.open_session("user", None, None).await.unwrap();
    fx.manager.navigate(a, &format!("{BASE}/")).await.unwrap();

    // The limit drops to 1 (what the governor does under pressure): only the session no task
    // owns is shed; both tasks keep their pages between steps.
    fx.set("browser.max_sessions", json!(1));
    fx.manager.housekeeping().await;
    let left: HashSet<Uuid> = fx.manager.sessions().iter().map(|s| s.id).collect();
    assert_eq!(left, HashSet::from([a, b]));
    assert!(!left.contains(&free));
    assert_eq!(
        fx.manager.snapshot(a, 300, 20_000).await.unwrap().title,
        "Home"
    );

    // A third task gets a clear refusal instead of taking another task's page.
    let err = fx
        .manager
        .open_session("agent", Some(Uuid::new_v4()), None)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Conflict);

    // When the tasks end their sessions close and the limit holds again.
    fx.manager.close_for_task(task_a).await;
    fx.manager.close_for_task(task_b).await;
    assert!(fx.manager.sessions().is_empty());
    fx.manager
        .open_session("agent", Some(Uuid::new_v4()), None)
        .await
        .unwrap();
}

/// Phase 9 leak audit: many tasks open, use and close their pages; no browser context, session
/// or worker outlives them.
#[tokio::test]
async fn repeated_task_sessions_leave_no_browser_context_behind() {
    let fx = Fx::new().await;
    let rounds = std::env::var("LAI_SOAK_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(25usize);
    for round in 0..rounds {
        let task = Uuid::new_v4();
        let id = fx
            .manager
            .open_session("agent", Some(task), None)
            .await
            .unwrap();
        fx.manager.navigate(id, &format!("{BASE}/")).await.unwrap();
        fx.manager.snapshot(id, 300, 20_000).await.unwrap();
        if round % 3 == 0 {
            // A user-opened session, closed by hand.
            let other = fx.manager.open_session("user", None, None).await.unwrap();
            assert!(fx.manager.close_session(other, "test", "user").await);
        }
        fx.manager.close_for_task(task).await;
        assert!(fx.manager.sessions().is_empty(), "round {round}");
        assert_eq!(fx.hosts.last().open_contexts(), 0, "round {round}");
        // With no session left the worker process is stopped, not kept around.
        let alive = fx
            .hosts
            .made
            .lock()
            .unwrap()
            .iter()
            .filter(|h| h.alive.load(std::sync::atomic::Ordering::SeqCst))
            .count();
        assert_eq!(
            alive, 0,
            "round {round}: a browser worker outlived its sessions"
        );
    }
    let opened = rounds + rounds.div_ceil(3);
    assert_eq!(fx.closed.lock().unwrap().len(), opened);
    fx.manager.stop().await.unwrap();
    assert_eq!(fx.manager.status().worker_pid, None);
}

// =============================================================================== downloads

#[tokio::test]
async fn downloads_are_configured_listed_cancelled_and_audited() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Fx::new().await;
    let mut c = ctx();
    assert!(
        fx.call("browser_open", json!({"url": format!("{BASE}/")}), &mut c)
            .await
            .ok
    );
    // The worker was told where downloads go and the limits; the folder exists, private.
    let host = fx.hosts.last();
    let config = host.configured.lock().unwrap().last().cloned().unwrap();
    let dir = fx._dir.path().join("downloads");
    assert_eq!(
        config["downloads"],
        json!({"dir": dir.display().to_string(), "timeout_seconds": 300, "max_bytes": 200 * 1024 * 1024})
    );
    let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);

    host.download_list.lock().unwrap().extend([
        json_map! {"id" => "g1", "state" => "completed", "name" => "report.pdf",
        "url" => format!("{BASE}/file"), "received_bytes" => 13, "total_bytes" => 13,
        "suggested_name" => "report.pdf", "error" => JsonValue::Null},
        json_map! {"id" => "g2", "state" => "in_progress", "name" => JsonValue::Null,
        "url" => format!("{BASE}/big"), "received_bytes" => 1, "total_bytes" => 9,
        "suggested_name" => "big.iso", "error" => JsonValue::Null},
    ]);
    let out = fx.call("browser_downloads", json!({}), &mut c).await;
    assert!(out.ok && out.untrusted, "{out:?}");
    assert_eq!(out.result["enabled"], true);
    assert_eq!(out.result["downloads"][0]["name"], "report.pdf");
    assert_eq!(out.result["downloads"][1]["state"], "in_progress");
    let out = fx
        .call("browser_downloads", json!({"cancel": "g2"}), &mut c)
        .await;
    assert!(out.ok);
    assert_eq!(
        *host.cancelled_downloads.lock().unwrap(),
        vec!["g2".to_string()]
    );
    // A finished download is audited once, with its name and origin (never its content).
    let audited: Vec<_> = fx
        .audit
        .events
        .lock()
        .unwrap()
        .clone()
        .into_iter()
        .filter(|e| e.event_type == "browser.download")
        .collect();
    assert_eq!(audited.len(), 1, "{audited:?}");
    assert_eq!(audited[0].details["name"], "report.pdf");
    assert_eq!(audited[0].details["origin"], BASE);

    // Turned off: the worker is told at the next call, and new downloads are denied there.
    fx.set("browser.downloads_enabled", json!(false));
    let out = fx.call("browser_downloads", json!({}), &mut c).await;
    assert_eq!(out.result["enabled"], false);
    assert_eq!(
        host.configured.lock().unwrap().last().unwrap()["downloads"],
        JsonValue::Null
    );
}

#[test]
fn a_downloads_folder_that_is_a_symlink_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let link = tmp.path().join("downloads");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(lai_agent::browser::prepare_downloads_dir(&link).is_err());
    let file = tmp.path().join("file");
    std::fs::write(&file, b"x").unwrap();
    assert!(lai_agent::browser::prepare_downloads_dir(&file).is_err());
    lai_agent::browser::prepare_downloads_dir(&tmp.path().join("a/b")).unwrap();
}

// =============================================================================== website sign-ins

const PASSWORD: &str = "correct-horse-battery";
const COOKIE: &str = "session-cookie-value";

/// The Keychain, in memory.
#[derive(Default)]
struct Keys(Mutex<std::collections::BTreeMap<(String, String), String>>);

#[async_trait::async_trait]
impl SecretStore for Keys {
    async fn put(&self, s: &str, a: &str, secret: &Secret) -> LaiResult<()> {
        let key = (s.to_string(), a.to_string());
        self.0.lock().unwrap().insert(key, secret.expose().into());
        Ok(())
    }
    async fn get(&self, s: &str, a: &str) -> LaiResult<Option<Secret>> {
        let key = (s.to_string(), a.to_string());
        Ok(self.0.lock().unwrap().get(&key).map(Secret::new))
    }
    async fn delete_service(&self, s: &str) -> LaiResult<i64> {
        let mut m = self.0.lock().unwrap();
        let before = m.len();
        m.retain(|(service, _), _| service != s);
        Ok((before - m.len()) as i64)
    }
}

#[derive(Default)]
struct LoginRows(Mutex<Vec<SiteLogin>>);

#[async_trait::async_trait]
impl SiteLoginStore for LoginRows {
    async fn list(&self) -> LaiResult<Vec<SiteLogin>> {
        Ok(self.0.lock().unwrap().clone())
    }
    async fn get(&self, id: Uuid) -> LaiResult<Option<SiteLogin>> {
        Ok(self.0.lock().unwrap().iter().find(|l| l.id == id).cloned())
    }
    async fn insert(&self, login: &SiteLogin) -> LaiResult<()> {
        self.0.lock().unwrap().push(login.clone());
        Ok(())
    }
    async fn update(&self, login: &SiteLogin) -> LaiResult<bool> {
        let mut rows = self.0.lock().unwrap();
        let row = rows.iter_mut().find(|l| l.id == login.id);
        Ok(row.map(|l| *l = login.clone()).is_some())
    }
    async fn delete(&self, id: Uuid) -> LaiResult<bool> {
        let mut rows = self.0.lock().unwrap();
        let before = rows.len();
        rows.retain(|l| l.id != id);
        Ok(rows.len() < before)
    }
}

/// A scripted sign-in window.
#[derive(Default)]
struct FakeWindow {
    begun: Mutex<Vec<JsonMap>>,
    answers: Mutex<Vec<JsonMap>>,
    step: Mutex<Option<&'static str>>,
    form: AtomicBool,
    closed_by_user: AtomicBool,
    stopped: AtomicBool,
}

#[async_trait::async_trait]
impl BrowserWorkerHost for FakeWindow {
    fn pid(&self) -> Option<i64> {
        Some(1)
    }
    fn alive(&self) -> bool {
        !self.stopped.load(Ordering::SeqCst)
    }
    async fn start(&self) -> LaiResult<JsonMap> {
        self.stopped.store(false, Ordering::SeqCst);
        Ok(JsonMap::new())
    }
    async fn call(&self, op: &str, _: f64, args: JsonMap) -> LaiResult<JsonMap> {
        if op == "begin" {
            self.begun.lock().unwrap().push(args);
            return Ok(JsonMap::new());
        }
        if op == "answer" {
            self.answers.lock().unwrap().push(args);
            return Ok(JsonMap::new());
        }
        let mut out = json_map! {
            "step" => *self.step.lock().unwrap(),
            "open" => !self.closed_by_user.load(Ordering::SeqCst),
            "origin" => "https://site.example",
            "sign_in_form" => self.form.load(Ordering::SeqCst),
            "filled_username" => true,
            "filled_password" => true,
        };
        if op == "finish" {
            out.insert(
                "cookies".into(),
                json!([{"name": "s", "value": COOKIE, "domain": "site.example", "path": "/"}]),
            );
        }
        Ok(out)
    }
    fn process_ids(&self) -> Vec<i64> {
        vec![1]
    }
    async fn shutdown(&self, _: f64) {
        self.stopped.store(true, Ordering::SeqCst);
    }
}

struct Logins {
    service: LoginService,
    keys: Arc<Keys>,
    window: Arc<FakeWindow>,
}

fn logins(fx: &Fx) -> Logins {
    let keys = Arc::new(Keys::default());
    let window = Arc::new(FakeWindow::default());
    let made = window.clone();
    let service = LoginService::new(LoginServiceDeps {
        store: Arc::new(LoginRows::default()),
        secrets: keys.clone(),
        window_factory: Some(Arc::new(move || {
            let host: Arc<dyn BrowserWorkerHost> = made.clone();
            host
        })),
        audit: fx.audit.clone(),
    });
    build_login_tools(&fx.tools, fx.manager.clone(), service.clone()).unwrap();
    fx.manager.set_login_sink(Arc::new(service.clone()));
    Logins {
        service,
        keys,
        window,
    }
}

fn site(password: Option<&str>) -> LoginsSavePayload {
    LoginsSavePayload {
        id: None,
        name: "Site".into(),
        login_url: "https://site.example/login".into(),
        username: "noeul".into(),
        password: password.map(str::to_string),
        agent_access: true,
    }
}

fn login_ctx() -> ToolContext {
    let mut tools: Vec<String> = ALL_BROWSER.iter().map(|s| s.to_string()).collect();
    tools.push("browser_use_login".into());
    let task = Uuid::new_v4();
    let principal = Principal {
        kind: PrincipalKind::Agent,
        name: format!("agent:{task}"),
        session_id: None,
        task_id: Some(task),
    };
    ToolContext::new(task, principal, tools, "pytest")
}

#[tokio::test]
async fn a_password_only_ever_reaches_the_sign_in_window() {
    let fx = Fx::new().await;
    let l = logins(&fx);
    l.service.save(site(Some(PASSWORD))).await.unwrap();
    let id = l.service.list().await.unwrap().logins[0].id;
    let mut c = login_ctx();

    // Not signed in yet: the task is told so, and nothing is asked of the user.
    let out = fx
        .call("browser_use_login", json!({"site": "site"}), &mut c)
        .await;
    assert!(!out.ok && format!("{out:?}").contains("Sign in"), "{out:?}");
    assert!(l.window.begun.lock().unwrap().is_empty());

    l.service.sign_in(id).await.unwrap();
    assert_eq!(
        l.window.begun.lock().unwrap()[0]["password"],
        json!(PASSWORD)
    );
    // The window still shows the form: nothing is kept and it stays open.
    l.window.form.store(true, Ordering::SeqCst);
    assert!(l.service.finish(false).await.is_err());
    assert!(l.service.list().await.unwrap().window.unwrap().sign_in_form);
    l.window.form.store(false, Ordering::SeqCst);
    l.service.finish(false).await.unwrap();
    assert!(l.window.stopped.load(Ordering::SeqCst));

    let approver = fx.approve_next(true, true);
    let out = fx
        .call("browser_use_login", json!({"site": "site.example"}), &mut c)
        .await;
    assert!(out.ok, "{out:?}");
    let pending = approver.await.unwrap();
    // A second use in the same task needs no new approval.
    let again = fx
        .call("browser_use_login", json!({"site": "Site"}), &mut c)
        .await;
    assert!(again.ok);
    // The session reached the browser, but neither secret nor user name reached the model,
    // the approval, the app or the audit log.
    let list = serde_json::to_string(&l.service.list().await.unwrap()).unwrap();
    let audit = format!("{:?}", fx.audit.types());
    for text in [format!("{out:?}{again:?}"), format!("{pending:?}"), audit] {
        assert!(!text.contains(PASSWORD) && !text.contains(COOKIE) && !text.contains("noeul"));
    }
    assert!(!list.contains(PASSWORD) && !list.contains(COOKIE));
    assert!(fx.audit.types().contains(&"login.use".to_string()));

    // Closing the task's browser keeps the session; signing out forgets it, not the password.
    fx.manager.close_for_task(c.task_id).await;
    assert_eq!(l.keys.0.lock().unwrap().len(), 2);
    l.service.sign_out(id).await.unwrap();
    assert_eq!(l.keys.0.lock().unwrap().len(), 1);
    l.service.delete(id).await.unwrap();
    assert!(l.keys.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_automatic_sign_in_asks_only_for_the_code_and_then_finishes() {
    let fx = Fx::new().await;
    let l = logins(&fx);
    l.service.save(site(Some(PASSWORD))).await.unwrap();
    let id = l.service.list().await.unwrap().logins[0].id;
    let code = |text: &str| LoginsAnswerPayload {
        code: Some(text.into()),
        ..LoginsAnswerPayload::default()
    };
    assert!(l.service.answer(code("1")).await.is_err()); // nothing is open
    l.service.sign_in(id).await.unwrap();
    assert_eq!(l.window.begun.lock().unwrap()[0]["automatic"], json!(true));

    *l.window.step.lock().unwrap() = Some("code");
    let window = l.service.list().await.unwrap().window.unwrap();
    assert_eq!(window.step.as_deref(), Some("code"));
    assert!(l.service.answer(code(" ")).await.is_err());
    assert!(l
        .service
        .answer(LoginsAnswerPayload::default())
        .await
        .is_err());
    l.service.answer(code("135 792")).await.unwrap();
    assert_eq!(l.window.answers.lock().unwrap()[0]["code"], json!("135792"));
    assert!(!format!("{:?}", code("135792")).contains("135792"));

    *l.window.step.lock().unwrap() = Some("done");
    let list = l.service.list().await.unwrap();
    assert!(list.window.is_none() && list.note.is_none());
    assert!(list.logins[0].signed_in_at.is_some());
    assert!(l.window.stopped.load(Ordering::SeqCst));

    // Without a saved password the user signs in in the window.
    let mut other = site(None);
    other.name = "Other".into();
    l.service.save(other).await.unwrap();
    let list = l.service.list().await.unwrap().logins;
    let other = list.iter().find(|x| x.name == "Other").unwrap().id;
    l.service.sign_in(other).await.unwrap();
    assert_eq!(l.window.begun.lock().unwrap()[1]["automatic"], json!(false));
}

#[tokio::test]
async fn a_task_cannot_use_a_sign_in_without_the_users_yes() {
    let fx = Fx::new().await;
    let l = logins(&fx);
    l.service.save(site(None)).await.unwrap();
    let id = l.service.list().await.unwrap().logins[0].id;
    l.service.sign_in(id).await.unwrap();
    l.service.finish(false).await.unwrap();

    let mut c = login_ctx();
    let denier = fx.approve_next(false, true);
    let out = fx
        .call("browser_use_login", json!({"site": "Site"}), &mut c)
        .await;
    assert!(!out.ok);
    denier.await.unwrap();
    assert!(!fx.audit.types().contains(&"login.use".to_string()));

    // Closed to tasks: not even its name is given away.
    let mut closed = site(None);
    closed.id = Some(id);
    closed.agent_access = false;
    l.service.save(closed).await.unwrap();
    let out = fx
        .call("browser_use_login", json!({"site": "Site"}), &mut c)
        .await;
    assert!(!out.ok && !format!("{out:?}").contains("site.example"));
}

#[tokio::test]
async fn a_saved_password_never_moves_to_another_site_or_user() {
    let fx = Fx::new().await;
    let l = logins(&fx);
    l.service.save(site(Some(PASSWORD))).await.unwrap();
    let id = l.service.list().await.unwrap().logins[0].id;
    let mut edit = site(None);
    edit.id = Some(id);
    edit.name = "Renamed".into();
    edit.login_url = "https://site.example/other".into();
    l.service.save(edit.clone()).await.unwrap();
    assert!(l.service.list().await.unwrap().logins[0].has_password);
    edit.login_url = "https://evil.example/login".into();
    l.service.save(edit).await.unwrap();
    assert!(!l.service.list().await.unwrap().logins[0].has_password);
    assert!(l.keys.0.lock().unwrap().is_empty());

    let mut plain = site(Some(PASSWORD));
    plain.login_url = "http://site.example/login".into();
    assert!(l.service.save(plain).await.is_err());
    assert!(!format!("{:?}", site(Some(PASSWORD))).contains(PASSWORD));
}

#[tokio::test]
async fn closing_the_window_yourself_keeps_a_finished_sign_in() {
    let fx = Fx::new().await;
    let l = logins(&fx);
    l.service.save(site(None)).await.unwrap();
    let id = l.service.list().await.unwrap().logins[0].id;
    l.service.sign_in(id).await.unwrap();
    assert!(l.service.sign_in(id).await.is_err()); // one window at a time
    l.window.closed_by_user.store(true, Ordering::SeqCst);
    let list = l.service.list().await.unwrap();
    assert!(list.window.is_none() && list.note.is_none());
    assert!(list.logins[0].signed_in_at.is_some());
}
