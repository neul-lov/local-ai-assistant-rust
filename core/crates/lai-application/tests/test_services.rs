//! Settings, permissions and the native UI push channel, with in-memory stores.
//!
//! Ports `test_settings_roundtrip_and_validation` (test_model_runtime.py), the permission parts of
//! test_phase35_core.py (approval deadline, confirm tier, timeout range) and
//! test_phase4_notifications.py (subscribe / push / ack / replay, show flag and TTL, approvals
//! denied with no UI). The SQLite immutability check of the outbox belongs to lai-infra-db.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::mpsc;
use uuid::Uuid;

use lai_application::notifications::{display, NotificationService, NO_UI_REASON};
use lai_application::permissions::PermissionService;
use lai_application::settings_service::SettingsService;
use lai_application::tasks::TaskRegistry;
use lai_contracts::base::{utc_now, Timestamp};
use lai_contracts::components::agent_core::{AgentTaskRecord, AgentTaskStatus};
use lai_contracts::components::native_ui::{
    DisconnectListener, NewUINotification, NotificationOutbox, UIConnections, UINotificationKind,
    UIPushNotification, NOTIFICATION_TTL_SECONDS,
};
use lai_contracts::components::permissions::{
    Capability, GrantScope, PermissionDecision, PermissionGrant, PermissionGrantStore,
    PermissionRequest,
};
use lai_contracts::dispatch::RequestContext;
use lai_contracts::errors::{ErrorCode, LaiResult};
use lai_contracts::ipc::{ServerEnvelope, ServerMessage};
use lai_contracts::lifecycle::Component;
use lai_contracts::security::PeerIdentity;
use lai_contracts::settings::setting_adapter;
use lai_contracts::tasks::TaskKind;
use lai_contracts::{json_map, JsonMap, JsonValue};

use common::*;

// --------------------------------------------------------------------------- fakes

#[derive(Default)]
struct MemGrants(Mutex<Vec<PermissionGrant>>);

#[async_trait]
impl PermissionGrantStore for MemGrants {
    async fn add(&self, grant: PermissionGrant) -> LaiResult<()> {
        self.0.lock().unwrap().push(grant);
        Ok(())
    }
    async fn remove(&self, grant_id: Uuid) -> LaiResult<bool> {
        let mut grants = self.0.lock().unwrap();
        let before = grants.len();
        grants.retain(|g| g.id != grant_id);
        Ok(grants.len() != before)
    }
    async fn list(&self) -> LaiResult<Vec<PermissionGrant>> {
        Ok(self.0.lock().unwrap().clone())
    }
}

struct Row {
    note: UIPushNotification,
    acked: bool,
}

/// The SQLite outbox's rules (notification_store.py) over a vector.
#[derive(Default)]
struct MemOutbox {
    rows: Mutex<Vec<Row>>,
    last: Mutex<i64>,
}

#[async_trait]
impl NotificationOutbox for MemOutbox {
    async fn add(
        &self,
        n: NewUINotification,
        now: Timestamp,
        ttl_seconds: i64,
    ) -> LaiResult<UIPushNotification> {
        let mut last = self.last.lock().unwrap();
        *last += 1;
        let note = UIPushNotification {
            seq: *last,
            id: Uuid::new_v4(),
            kind: n.kind,
            level: n.level,
            title: n.title,
            body: n.body,
            approval_id: n.approval_id,
            task_id: n.task_id,
            confirm: n.confirm,
            created_at: now,
            expires_at: now.plus_seconds(ttl_seconds as f64),
            show_system_notification: true,
        };
        self.rows.lock().unwrap().push(Row {
            note: note.clone(),
            acked: false,
        });
        Ok(note)
    }
    async fn pending(
        &self,
        after_seq: i64,
        now: Timestamp,
        limit: i64,
    ) -> LaiResult<Vec<UIPushNotification>> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .filter(|r| !r.acked && r.note.seq > after_seq && r.note.expires_at > now)
            .take(limit as usize)
            .map(|r| r.note.clone())
            .collect())
    }
    async fn mark_delivered(&self, _seqs: Vec<i64>, _now: Timestamp) -> LaiResult<()> {
        Ok(())
    }
    async fn ack(&self, seqs: Vec<i64>, _now: Timestamp) -> LaiResult<i64> {
        let mut n = 0;
        for row in self.rows.lock().unwrap().iter_mut() {
            if seqs.contains(&row.note.seq) && !row.acked {
                row.acked = true;
                n += 1;
            }
        }
        Ok(n)
    }
    async fn ack_for_approval(&self, approval_id: Uuid, _now: Timestamp) -> LaiResult<Vec<i64>> {
        let mut seqs = Vec::new();
        for row in self.rows.lock().unwrap().iter_mut() {
            if row.note.approval_id == Some(approval_id)
                && row.note.kind == UINotificationKind::ApprovalRequired
                && !row.acked
            {
                row.acked = true;
                seqs.push(row.note.seq);
            }
        }
        Ok(seqs)
    }
    async fn purge(&self, now: Timestamp) -> LaiResult<i64> {
        let mut rows = self.rows.lock().unwrap();
        let before = rows.len();
        rows.retain(|r| r.note.expires_at >= now);
        Ok((before - rows.len()) as i64)
    }
    async fn last_seq(&self) -> LaiResult<i64> {
        Ok(*self.last.lock().unwrap())
    }
}

/// The IPC server's connections: each one is a channel the test reads its pushed events from.
#[derive(Default)]
struct FakeConnections {
    open: Mutex<HashMap<Uuid, mpsc::UnboundedSender<ServerEnvelope>>>,
    listeners: Mutex<Vec<DisconnectListener>>,
}

impl FakeConnections {
    fn connect(&self) -> (Uuid, mpsc::UnboundedReceiver<ServerEnvelope>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let id = Uuid::new_v4();
        self.open.lock().unwrap().insert(id, tx);
        (id, rx)
    }

    async fn close(&self, id: Uuid) {
        self.open.lock().unwrap().remove(&id);
        let futures: Vec<_> = self
            .listeners
            .lock()
            .unwrap()
            .iter()
            .map(|l| l(id))
            .collect();
        for f in futures {
            f.await;
        }
    }
}

#[async_trait]
impl UIConnections for FakeConnections {
    async fn send_to(&self, connection_id: Uuid, event: ServerEnvelope) -> bool {
        match self.open.lock().unwrap().get(&connection_id) {
            Some(tx) => tx.send(event).is_ok(),
            None => false,
        }
    }
    fn add_disconnect_listener(&self, listener: DisconnectListener) {
        self.listeners.lock().unwrap().push(listener);
    }
}

fn ctx(connection_id: Uuid) -> RequestContext {
    RequestContext {
        connection_id,
        session_id: Uuid::new_v4(),
        request_id: Uuid::new_v4(),
        peer: PeerIdentity {
            uid: 501,
            gid: 20,
            pid: None,
        },
        client_name: "LocalAIAssistant".into(),
        timeout_ms: 120_000,
    }
}

struct Stack {
    settings: Arc<Mutex<JsonMap>>,
    audit: Arc<MemAudit>,
    tasks: TaskRegistry,
    permissions: Arc<PermissionService>,
    notifications: Arc<NotificationService>,
    outbox: Arc<MemOutbox>,
    connections: Arc<FakeConnections>,
}

fn stack(approval_timeout: i64) -> Stack {
    let settings = Arc::new(Mutex::new(json_map! {
        "ui.show_notifications" => true,
        "ui.approval_disconnect_grace_seconds" => 15,
        "permissions.approval_timeout_seconds" => approval_timeout,
    }));
    let audit = Arc::new(MemAudit::default());
    let tasks = TaskRegistry::new();
    let timeout = {
        let settings = settings.clone();
        Arc::new(move || {
            settings.lock().unwrap()["permissions.approval_timeout_seconds"]
                .as_i64()
                .unwrap()
        })
    };
    let permissions = Arc::new(PermissionService::new(
        Arc::new(MemGrants::default()),
        audit.clone(),
        tasks.clone(),
        timeout,
    ));
    let outbox = Arc::new(MemOutbox::default());
    let setting = {
        let settings = settings.clone();
        Arc::new(move |key: &str| {
            settings
                .lock()
                .unwrap()
                .get(key)
                .cloned()
                .unwrap_or(JsonValue::Null)
        })
    };
    let notifications = NotificationService::new(outbox.clone(), permissions.clone(), setting);
    permissions.add_listener(notifications.approval_listener());
    let connections = Arc::new(FakeConnections::default());
    notifications.attach(connections.clone());
    Stack {
        settings,
        audit,
        tasks,
        permissions,
        notifications,
        outbox,
        connections,
    }
}

fn browser_request(confirm: bool) -> PermissionRequest {
    PermissionRequest {
        resource: Some("submit:https://example.com".into()),
        preview: Some("click 'Send'".into()),
        confirm,
        ..PermissionRequest::new(
            Capability::BrowserAutomation,
            "agent:pytest",
            "An agent task wants to submit a form in the browser.",
        )
    }
}

impl Stack {
    /// Start a request and wait until it is pending (or already decided).
    async fn ask(
        &self,
        request: PermissionRequest,
    ) -> tokio::task::JoinHandle<LaiResult<PermissionDecision>> {
        let permissions = self.permissions.clone();
        let task = tokio::spawn(async move { permissions.request(request).await });
        for _ in 0..200 {
            if !self.permissions.pending().is_empty() || task.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        task
    }
}

async fn next_notification(rx: &mut mpsc::UnboundedReceiver<ServerEnvelope>) -> UIPushNotification {
    let envelope = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("a notification")
        .expect("connection open");
    match envelope.message {
        ServerMessage::UINotification(payload) => payload.notification,
        other => panic!("unexpected event {other:?}"),
    }
}

fn task_record(status: AgentTaskStatus) -> AgentTaskRecord {
    let now = utc_now();
    AgentTaskRecord {
        id: Uuid::parse_str("66666666-7777-4888-8999-aaaaaaaaaaaa").unwrap(),
        session_id: None,
        goal: "요약해줘 \u{202e}exe.txt\u{07}".into(),
        status,
        allowed_tools: vec![],
        max_steps: 5,
        step_count: 1,
        tool_calls: 0,
        tainted: false,
        answer: None,
        error_code: None,
        error: None,
        requested_by: "pytest".into(),
        resume_count: 0,
        created_at: now,
        updated_at: now,
        finished_at: None,
        scheduler_run_id: None,
        local_only: false,
    }
}

// --------------------------------------------------------------------------- settings

#[tokio::test]
async fn settings_roundtrip_and_validation() {
    let settings = SettingsService::new(Arc::new(MemSettings::new()), 15 * GB);
    settings.start().await.unwrap();
    let keys: Vec<String> = SettingsService::definitions(None)
        .into_iter()
        .map(|d| d.key)
        .collect();
    for key in [
        "inference.temperature",
        "inference.top_p",
        "inference.top_k",
        "inference.context_length",
        "inference.max_response_length",
        "screen.capture_enabled",
        "accounts.read_only",
        "permissions.approval_timeout_seconds",
        "memory.persist_chat",
        "scheduler.max_concurrent_tasks",
        "ui.appearance",
        "ui.chat_hotkey",
        "ui.start_core_with_app",
        "resources.model_memory_budget_bytes",
    ] {
        assert!(keys.iter().any(|k| k == key), "{key}");
    }
    let updated = settings
        .update(
            json_map! {"inference.temperature" => 0.2, "ui.appearance" => "dark"},
            "pytest",
        )
        .await
        .unwrap();
    assert_eq!(updated["inference.temperature"], 0.2);
    assert_eq!(updated["ui.appearance"], "dark");
    assert_eq!(settings.inference_params().temperature, 0.2);
    for bad in [
        json_map! {"inference.temperature" => 9},
        json_map! {"ui.appearance" => "pink"},
        json_map! {"inference.max_response_length" => 9000, "inference.context_length" => 4096},
    ] {
        let err = settings.update(bad.clone(), "pytest").await.unwrap_err();
        assert_eq!(err.code, ErrorCode::ValidationFailed, "{bad:?}");
    }
    let err = settings
        .update(json_map! {"no.such.key" => 1}, "pytest")
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
    // A rejected update changes nothing.
    let keys = ["ui.appearance".to_string()];
    assert_eq!(
        settings.snapshot(Some(&keys)).unwrap(),
        json_map! {"ui.appearance" => "dark"}
    );
    assert_eq!(
        settings
            .snapshot(Some(&["nope".to_string()]))
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
}

#[tokio::test]
async fn engine_options_come_from_settings_and_are_validated() {
    use lai_contracts::components::model_runtime::EngineOptions;

    let settings = SettingsService::new(Arc::new(MemSettings::new()), 15 * GB);
    settings.start().await.unwrap();
    // The setting defaults are the contract defaults (the engines' old fixed values).
    assert_eq!(settings.engine_options(), EngineOptions::default());
    assert_eq!(settings.engine_options().llama_cpp.gpu_layers, -1);
    assert_eq!(settings.engine_options().mlx.cache_limit_mb, 512);
    settings
        .update(
            json_map! {
                "inference.llama_cpp.gpu_layers" => 0,
                "inference.llama_cpp.batch_size" => 1024,
                "inference.llama_cpp.threads" => 8,
                "inference.llama_cpp.flash_attention" => true,
                "inference.llama_cpp.use_mmap" => false,
                "inference.llama_cpp.min_p" => 0.05,
                "inference.llama_cpp.repeat_penalty" => 1.1,
                "inference.mlx.cache_limit_mb" => 0,
                "inference.mlx.min_p" => 0.2,
                "inference.mlx.repetition_penalty" => 1.5,
            },
            "pytest",
        )
        .await
        .unwrap();
    let options = settings.engine_options();
    options.validate().unwrap();
    let l = &options.llama_cpp;
    assert_eq!(
        (
            l.gpu_layers,
            l.batch_size,
            l.threads,
            l.flash_attention,
            l.use_mmap
        ),
        (0, 1024, 8, true, false)
    );
    assert_eq!((l.min_p, l.repeat_penalty), (0.05, 1.1));
    let m = &options.mlx;
    assert_eq!(
        (m.cache_limit_mb, m.min_p, m.repetition_penalty),
        (0, 0.2, 1.5)
    );
    for bad in [
        json_map! {"inference.llama_cpp.gpu_layers" => -2},
        json_map! {"inference.llama_cpp.batch_size" => 16},
        json_map! {"inference.llama_cpp.threads" => 129},
        json_map! {"inference.llama_cpp.repeat_penalty" => 0.9},
        json_map! {"inference.mlx.min_p" => 1.5},
        json_map! {"inference.mlx.cache_limit_mb" => 9000},
        json_map! {"inference.llama_cpp.flash_attention" => "yes"},
    ] {
        let err = settings.update(bad.clone(), "pytest").await.unwrap_err();
        assert_eq!(err.code, ErrorCode::ValidationFailed, "{bad:?}");
    }
    assert_eq!(settings.engine_options(), options);
}

#[tokio::test]
async fn startup_model_needs_the_flag_and_an_id() {
    let settings = SettingsService::new(Arc::new(MemSettings::new()), 15 * GB);
    settings.start().await.unwrap();
    assert_eq!(settings.startup_model(), None);
    settings
        .update(
            json_map! {"model.default_id" => "mlx-tiny", "model.load_on_startup" => true},
            "pytest",
        )
        .await
        .unwrap();
    assert_eq!(settings.startup_model().as_deref(), Some("mlx-tiny"));
    // The configured budget caps the setting.
    let capped = SettingsService::new(Arc::new(MemSettings::new()), 3 * GB);
    capped.start().await.unwrap();
    assert_eq!(capped.model_budget_bytes(), 3 * GB);
}

#[test]
fn approval_timeout_range_is_10_to_3600_seconds() {
    let adapter = setting_adapter("permissions.approval_timeout_seconds").unwrap();
    assert_eq!(adapter.validate(&JsonValue::from(10), true).unwrap(), 10);
    assert_eq!(
        adapter.validate(&JsonValue::from(3600), true).unwrap(),
        3600
    );
    for bad in [9, 3601] {
        assert!(adapter.validate(&JsonValue::from(bad), true).is_err());
    }
}

// --------------------------------------------------------------------------- permissions

#[tokio::test]
async fn approval_wait_is_capped_by_the_callers_deadline() {
    let s = stack(2);
    let started = Instant::now();
    let decision = s
        .permissions
        .request(PermissionRequest {
            resource: Some("/x".into()),
            max_wait_seconds: Some(0.2),
            ..PermissionRequest::new(Capability::FileRead, "pytest", "read a model")
        })
        .await
        .unwrap();
    assert!(!decision.allowed);
    assert_eq!(decision.reason, "approval timed out");
    assert!(started.elapsed() < Duration::from_millis(1500)); // the service default here is 2 s
    assert!(s.permissions.pending().is_empty());
    assert!(s.tasks.list().is_empty());
}

#[tokio::test]
async fn irreversible_action_needs_a_confirmed_one_time_approval() {
    let s = stack(1);
    // Allowing without the explicit confirmation, or for longer than this one call, is refused.
    for (confirm, scope) in [(false, GrantScope::Once), (true, GrantScope::Session)] {
        let asking = s.ask(browser_request(true)).await;
        let pending = s.permissions.pending()[0].clone();
        assert!(pending.confirm);
        assert_eq!(pending.preview.as_deref(), Some("click 'Send'"));
        let err = s
            .permissions
            .decide(pending.id, true, scope, confirm)
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ValidationFailed);
        s.permissions
            .decide(pending.id, false, GrantScope::Once, false)
            .await
            .unwrap();
        let decision = asking.await.unwrap().unwrap();
        assert!(!decision.allowed);
        assert_eq!(decision.reason, "denied by user");
    }

    let asking = s.ask(browser_request(true)).await;
    let pending = s.permissions.pending()[0].clone();
    s.permissions
        .decide(pending.id, true, GrantScope::Once, true)
        .await
        .unwrap();
    let decision = asking.await.unwrap().unwrap();
    assert!(decision.allowed);
    assert_eq!(decision.reason, "approved by user");
    // The grant was for that one call only: the next call asks again (and times out unanswered).
    let again = s.permissions.request(browser_request(true)).await.unwrap();
    assert!(!again.allowed);
    assert_eq!(again.reason, "approval timed out");
    // Unknown approvals cannot be decided.
    let err = s
        .permissions
        .decide(Uuid::new_v4(), true, GrantScope::Once, true)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
}

#[tokio::test]
async fn session_and_persistent_grants_are_remembered_and_revocable() {
    let s = stack(5);
    let asking = s.ask(browser_request(false)).await;
    let pending = s.permissions.pending()[0].clone();
    s.permissions
        .decide(pending.id, true, GrantScope::Session, false)
        .await
        .unwrap();
    assert_eq!(
        asking.await.unwrap().unwrap().scope,
        Some(GrantScope::Session)
    );
    // Covered by the session grant: no new approval.
    let again = s.permissions.request(browser_request(false)).await.unwrap();
    assert!(again.allowed);
    assert_eq!(again.reason, "existing session grant");

    let file = || PermissionRequest::new(Capability::FileWrite, "pytest", "save a file");
    let asking = s.ask(file()).await;
    let pending = s.permissions.pending()[0].clone();
    s.permissions
        .decide(pending.id, true, GrantScope::Persistent, false)
        .await
        .unwrap();
    assert!(asking.await.unwrap().unwrap().allowed);
    let grants = s.permissions.list_grants().await.unwrap();
    assert_eq!(grants.len(), 2);
    for grant in grants {
        assert!(s.permissions.revoke(grant.id, "pytest").await.unwrap());
    }
    assert!(!s
        .permissions
        .revoke(Uuid::new_v4(), "pytest")
        .await
        .unwrap());
    assert!(!s.permissions.check(&file()).await.unwrap().allowed);
    let types = s.audit.types();
    assert_eq!(
        types.iter().filter(|t| *t == "permission.revoke").count(),
        2
    );
    assert!(types.contains(&"permission.check".to_string()));
    assert!(types.contains(&"permission.decision".to_string()));
}

#[tokio::test]
async fn cancelling_the_approval_wait_task_denies_it() {
    let s = stack(30);
    let asking = s.ask(browser_request(false)).await;
    let task = s
        .tasks
        .list()
        .into_iter()
        .find(|t| t.kind == TaskKind::ApprovalWait)
        .unwrap();
    assert!(task.cancellable);
    assert!(s.tasks.cancel(task.id).await);
    let decision = asking.await.unwrap().unwrap();
    assert!(!decision.allowed);
    assert!(s.permissions.pending().is_empty());
}

#[tokio::test]
async fn an_abandoned_request_is_reported_as_cancelled() {
    let s = stack(30);
    let seen: Arc<Mutex<Vec<(Option<bool>, String)>>> = Arc::default();
    let sink = seen.clone();
    s.permissions
        .add_listener(Arc::new(move |_a, allowed, reason| {
            sink.lock().unwrap().push((allowed, reason));
            Box::pin(async {})
        }));
    let asking = s.ask(browser_request(false)).await;
    asking.abort();
    let _ = asking.await;
    wait_for(|| async { seen.lock().unwrap().len() == 2 }).await;
    assert_eq!(
        seen.lock().unwrap()[1],
        (Some(false), "cancelled".to_string())
    );
    assert!(s.permissions.pending().is_empty());
}

// --------------------------------------------------------------------------- notifications

#[tokio::test]
async fn subscribe_push_ack_and_replay() {
    let s = stack(30);
    let (conn, mut rx) = s.connections.connect();
    let (start_seq, replay, grace) = s.notifications.subscribe(&ctx(conn), 0).await.unwrap();
    assert!(replay.is_empty());
    assert_eq!(grace, 15);

    let asking = s.ask(browser_request(true)).await;
    let alert = next_notification(&mut rx).await;
    assert_eq!(alert.kind, UINotificationKind::ApprovalRequired);
    assert!(alert.confirm && alert.show_system_notification);
    assert_eq!(alert.title, "Confirmation needed");
    assert!(alert.body.contains("click 'Send'"));
    let approval = s.permissions.pending()[0].clone();
    assert_eq!(alert.approval_id, Some(approval.id));
    assert!(alert.seq > start_seq);
    s.permissions
        .decide(approval.id, true, GrantScope::Once, true)
        .await
        .unwrap();
    assert!(asking.await.unwrap().unwrap().allowed);
    let resolved = next_notification(&mut rx).await;
    assert_eq!(resolved.kind, UINotificationKind::ApprovalResolved);
    assert_eq!(resolved.title, "Approved");

    // A task update; its goal is neutralized before it is shown.
    s.notifications
        .on_task(&task_record(AgentTaskStatus::Succeeded))
        .await
        .unwrap();
    s.notifications
        .on_task(&task_record(AgentTaskStatus::Succeeded))
        .await
        .unwrap(); // same state: once only
    let done = next_notification(&mut rx).await;
    assert_eq!(done.kind, UINotificationKind::TaskUpdate);
    assert_eq!(done.title, "Task finished");
    assert_eq!(done.body, "요약해줘 exe.txt");
    assert!(rx.try_recv().is_err());

    // The approval alert was acknowledged when it was resolved; ack the other two.
    assert_eq!(
        s.notifications
            .ack(&[resolved.seq, done.seq, done.seq])
            .await
            .unwrap(),
        2
    );
    assert_eq!(s.notifications.ack(&[resolved.seq]).await.unwrap(), 0);
    s.connections.close(conn).await;

    // While no UI is connected, notifications wait in the outbox.
    assert_eq!(s.notifications.subscriber_count(), 0);
    let id = task_record(AgentTaskStatus::Failed).id;
    s.notifications
        .on_task(&task_record(AgentTaskStatus::Failed))
        .await
        .unwrap();
    s.notifications
        .on_browser_closed(id, "memory limit reached")
        .await
        .unwrap();
    s.notifications
        .on_browser_closed(id, "agent task finished")
        .await
        .unwrap(); // silent

    let (conn, _rx) = s.connections.connect();
    let (last_seq, replay, _) = s.notifications.subscribe(&ctx(conn), 0).await.unwrap();
    let kinds: Vec<(UINotificationKind, String)> =
        replay.iter().map(|n| (n.kind, n.title.clone())).collect();
    assert_eq!(
        kinds,
        [
            (UINotificationKind::TaskUpdate, "Task failed".to_string()),
            (
                UINotificationKind::Browser,
                "Browser session closed".to_string()
            )
        ]
    );
    assert_eq!(
        replay[1].body,
        "A browser session was closed: memory limit reached."
    );
    assert_eq!(last_seq, replay.last().unwrap().seq);
    // Not acked yet: another subscribe replays them again; after_seq skips older ones.
    let (_, again, _) = s
        .notifications
        .subscribe(&ctx(conn), replay[0].seq)
        .await
        .unwrap();
    assert_eq!(
        again.iter().map(|n| n.kind).collect::<Vec<_>>(),
        [UINotificationKind::Browser]
    );
    let seqs: Vec<i64> = replay.iter().map(|n| n.seq).collect();
    assert_eq!(s.notifications.ack(&seqs).await.unwrap(), 2);
    assert!(s
        .notifications
        .subscribe(&ctx(conn), 0)
        .await
        .unwrap()
        .1
        .is_empty());
}

#[tokio::test]
async fn show_notifications_setting_and_ttl() {
    let s = stack(30);
    s.settings
        .lock()
        .unwrap()
        .insert("ui.show_notifications".into(), false.into());
    s.notifications
        .on_task(&task_record(AgentTaskStatus::Interrupted))
        .await
        .unwrap();
    let (conn, _rx) = s.connections.connect();
    let (_, replay, _) = s.notifications.subscribe(&ctx(conn), 0).await.unwrap();
    assert_eq!(replay.len(), 1);
    let note = &replay[0];
    assert!(!note.show_system_notification);
    assert_eq!(note.title, "Task interrupted");
    assert_eq!(
        note.expires_at.seconds_since(&note.created_at),
        NOTIFICATION_TTL_SECONDS as f64
    );
    // Past the 600 s reconnect window the notification is no longer replayed.
    let later = s
        .outbox
        .pending(0, note.expires_at.plus_seconds(1.0), 10)
        .await
        .unwrap();
    assert!(later.is_empty());
}

#[tokio::test]
async fn approvals_are_denied_when_no_ui_is_connected() {
    let s = stack(120);
    s.settings
        .lock()
        .unwrap()
        .insert("ui.approval_disconnect_grace_seconds".into(), 1.into());
    let (conn, mut rx) = s.connections.connect();
    s.notifications.subscribe(&ctx(conn), 0).await.unwrap();
    let asking = s.ask(browser_request(true)).await;
    assert_eq!(
        next_notification(&mut rx).await.kind,
        UINotificationKind::ApprovalRequired
    );
    s.connections.close(conn).await; // the UI goes away with the approval still open

    // Denied after the grace period, not the 120 s timeout.
    let decision = tokio::time::timeout(Duration::from_secs(5), asking)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!decision.allowed);
    assert!(decision.reason.contains(NO_UI_REASON));
    // From now on, a new approval is denied at once.
    let started = Instant::now();
    let decision = tokio::time::timeout(
        Duration::from_secs(2),
        s.permissions.request(browser_request(false)),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!decision.allowed);
    assert!(started.elapsed() < Duration::from_secs(1));

    // A UI that comes back gets its approvals again.
    let (conn, mut rx) = s.connections.connect();
    s.notifications.subscribe(&ctx(conn), 0).await.unwrap();
    let asking = s.ask(browser_request(true)).await;
    let alert = next_notification(&mut rx).await;
    assert_eq!(alert.kind, UINotificationKind::ApprovalRequired);
    s.permissions
        .decide(alert.approval_id.unwrap(), false, GrantScope::Once, false)
        .await
        .unwrap();
    assert!(!asking.await.unwrap().unwrap().allowed);
}

#[tokio::test]
async fn component_health_counts_subscribers() {
    let s = stack(30);
    s.notifications.start().await.unwrap();
    let (conn, _rx) = s.connections.connect();
    s.notifications.subscribe(&ctx(conn), 0).await.unwrap();
    let health = s.notifications.check_health().await;
    assert_eq!(
        health.detail.as_deref(),
        Some("1 app connection(s) subscribed")
    );
    s.notifications.stop().await.unwrap();
    assert_eq!(s.notifications.subscriber_count(), 0);
}

#[test]
fn banner_text_drops_control_and_direction_characters() {
    // Line breaks stay: bodies are multi-line.
    assert_eq!(display("a\u{202e}b\u{07}c\u{200b}\n"), "abc\n");
}
