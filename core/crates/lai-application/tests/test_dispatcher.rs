//! RequestRouter registration/dispatch and the system handlers (ping, health, backup).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use uuid::Uuid;

use lai_application::dispatcher::RequestRouter;
use lai_application::handlers::SystemHandlers;
use lai_contracts::audit::{AuditEvent, AuditSink};
use lai_contracts::base::utc_now;
use lai_contracts::dispatch::{EventSink, HealthProvider, RequestContext, RequestDispatcher};
use lai_contracts::errors::{ErrorCode, LaiError, LaiResult};
use lai_contracts::ipc::{
    ClientEnvelope, ClientMessage, EmptyPayload, PingPayload, ServerEnvelope, ServerMessage,
};
use lai_contracts::lifecycle::{ComponentHealth, ComponentState};
use lai_contracts::security::PeerIdentity;
use lai_contracts::storage::{BackupInfo, BackupService};

struct NoEvents;

#[async_trait]
impl EventSink for NoEvents {
    async fn emit(&self, _event: ServerEnvelope) {}
    async fn publish(&self, _event: ServerEnvelope) {}
}

#[derive(Default)]
struct Audit(Mutex<Vec<AuditEvent>>);

#[async_trait]
impl AuditSink for Audit {
    async fn record(&self, event: AuditEvent) -> LaiResult<()> {
        self.0.lock().unwrap().push(event);
        Ok(())
    }
}

struct Health(Vec<bool>);

#[async_trait]
impl HealthProvider for Health {
    async fn component_health(&self) -> Vec<ComponentHealth> {
        self.0
            .iter()
            .enumerate()
            .map(|(i, healthy)| ComponentHealth {
                name: format!("c{i}"),
                state: ComponentState::Running,
                healthy: *healthy,
                detail: None,
            })
            .collect()
    }

    fn uptime_seconds(&self) -> f64 {
        1.5
    }
}

struct Backup(bool);

#[async_trait]
impl BackupService for Backup {
    async fn create_backup(&self) -> LaiResult<BackupInfo> {
        if self.0 {
            Ok(BackupInfo {
                path: PathBuf::from("/backups/b1.db"),
                size_bytes: 42,
                created_at: utc_now(),
            })
        } else {
            Err(LaiError::internal("disk full"))
        }
    }
}

fn ctx() -> RequestContext {
    RequestContext {
        connection_id: Uuid::new_v4(),
        session_id: Uuid::new_v4(),
        request_id: Uuid::new_v4(),
        peer: PeerIdentity {
            uid: 501,
            gid: 20,
            pid: None,
        },
        client_name: "test".into(),
        timeout_ms: 30_000,
    }
}

fn system_router(health: Vec<bool>, backup_ok: bool) -> (RequestRouter, Arc<Audit>) {
    let audit = Arc::new(Audit::default());
    let handlers = Arc::new(SystemHandlers::new(
        Arc::new(Health(health)),
        Arc::new(Backup(backup_ok)),
        audit.clone(),
        "0.1.0",
    ));
    let router = RequestRouter::new();
    handlers.register(&router).unwrap();
    (router, audit)
}

async fn send(router: &RequestRouter, message: ClientMessage) -> LaiResult<ServerEnvelope> {
    let dispatcher: &dyn RequestDispatcher = router;
    dispatcher
        .dispatch(
            ClientEnvelope::request(message, None),
            ctx(),
            Arc::new(NoEvents),
        )
        .await
}

#[tokio::test]
async fn ping_echoes_nonce_with_same_request_id() {
    let (router, _) = system_router(vec![true], true);
    let request = ClientEnvelope::request(
        ClientMessage::Ping(PingPayload {
            nonce: Some("n1".into()),
        }),
        None,
    );
    let id = request.request_id;
    let reply = router
        .dispatch(request, ctx(), Arc::new(NoEvents))
        .await
        .unwrap();
    assert_eq!(reply.request_id, id);
    match reply.message {
        ServerMessage::Pong(pong) => assert_eq!(pong.nonce.as_deref(), Some("n1")),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn health_status_reflects_components() {
    for (states, expected) in [
        (vec![true, true], "ok"),
        (vec![true, false], "degraded"),
        (vec![false, false], "failing"),
    ] {
        let (router, _) = system_router(states, true);
        let reply = send(&router, ClientMessage::Health(EmptyPayload {}))
            .await
            .unwrap();
        match reply.message {
            ServerMessage::HealthReport(report) => {
                assert_eq!(report.status.as_str(), expected);
                assert_eq!(report.server_version, "0.1.0");
                assert_eq!(report.components.len(), 2);
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}

#[tokio::test]
async fn backup_success_and_failure_are_audited() {
    let (router, audit) = system_router(vec![true], true);
    let reply = send(&router, ClientMessage::Backup(EmptyPayload {}))
        .await
        .unwrap();
    match reply.message {
        ServerMessage::BackupResult(result) => {
            assert_eq!(result.backup_file, "/backups/b1.db");
            assert_eq!(result.size_bytes, 42);
        }
        other => panic!("unexpected {other:?}"),
    }
    let (router, failed_audit) = system_router(vec![true], false);
    let err = send(&router, ClientMessage::Backup(EmptyPayload {}))
        .await
        .unwrap_err();
    assert_eq!(err.message, "disk full");
    let ok = audit.0.lock().unwrap();
    assert_eq!(ok.len(), 1);
    assert_eq!(ok[0].event_type, "storage.backup");
    let failed = failed_audit.0.lock().unwrap();
    assert_eq!(failed.len(), 1);
    assert!(failed[0].details.contains_key("error_type"));
}

#[tokio::test]
async fn unregistered_type_is_unknown_message_type() {
    let router = RequestRouter::new();
    let err = send(&router, ClientMessage::Ping(PingPayload { nonce: None }))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::UnknownMessageType);
    assert_eq!(err.message, "no handler for message type");
}

#[test]
fn registration_rules() {
    let (router, _) = system_router(vec![true], true);
    assert!(router.registered_types().contains("system.ping"));
    let again = router.register("system.ping", |request, _| async move {
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::Pong(lai_contracts::ipc::PongPayload {
                nonce: None,
                server_time: utc_now(),
            }),
        ))
    });
    assert_eq!(
        again.unwrap_err().message,
        "handler already registered for system.ping"
    );
    let transport = router.register("auth.hello", |request, _| async move {
        Err(LaiError::internal(format!("{}", request.request_id)))
    });
    assert!(transport.is_err());
    let unknown = router.register("no.such", |request, _| async move {
        Err(LaiError::internal(format!("{}", request.request_id)))
    });
    assert!(unknown.is_err());
}
