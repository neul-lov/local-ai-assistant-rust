//! End-to-end IPC tests over a real Unix domain socket (port of
//! `tests/integration/test_ipc_server.py`).
//!
//! The Python suite drives the full `CoreApplication`; here the server runs with a fake
//! [`RequestDispatcher`] (`system.ping` handler with `sleep:` / `raise:` nonces) and an in-memory
//! audit sink. Tests that need the real application (component health list, backup, SQLite
//! token scan, instance lock, directory modes) belong to the composition-root crate.

use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use lai_contracts::audit::{AuditEvent, AuditSink};
use lai_contracts::base::utc_now;
use lai_contracts::config::IPCConfig;
use lai_contracts::dispatch::{EventSink, RequestContext, RequestDispatcher};
use lai_contracts::errors::{ErrorCode, ErrorKind, LaiError, LaiResult};
use lai_contracts::ipc::{
    ClientEnvelope, ClientMessage, PongPayload, ServerEnvelope, ServerMessage,
};
use lai_contracts::ipc_payloads::ChatDeltaPayload;
use lai_contracts::security::PeerVerifier;
use lai_infra_ipc::{read_token_file, ClientError, ConnectOptions, IpcClient, UnixSocketIpcServer};
use lai_platform::{current_euid, KernelPeerVerifier};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::Notify;
use uuid::Uuid;

const NIL: &str = "00000000-0000-0000-0000-000000000000";

// --------------------------------------------------------------------------- fakes

#[derive(Default)]
struct SlowPing {
    started: Notify,
    started_flag: AtomicBool,
    cancelled: AtomicBool,
    cancelled_notify: Notify,
}

impl SlowPing {
    async fn wait_started(&self) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !self.started_flag.load(Ordering::SeqCst) {
                let notified = self.started.notified();
                if self.started_flag.load(Ordering::SeqCst) {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("handler did not start");
    }

    async fn wait_cancelled(&self) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !self.cancelled.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("handler was not cancelled");
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// Marks the handler cancelled when its future is dropped before finishing.
struct CancelGuard<'a> {
    handler: &'a SlowPing,
    finished: bool,
}

impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.handler.cancelled.store(true, Ordering::SeqCst);
            self.handler.cancelled_notify.notify_waiters();
        }
    }
}

struct FakeDispatcher {
    handler: Arc<SlowPing>,
}

#[async_trait]
impl RequestDispatcher for FakeDispatcher {
    async fn dispatch(
        &self,
        request: ClientEnvelope,
        ctx: RequestContext,
        events: Arc<dyn EventSink>,
    ) -> LaiResult<ServerEnvelope> {
        let ClientMessage::Ping(payload) = &request.message else {
            return Err(LaiError::not_found("no handler"));
        };
        let nonce = payload.nonce.clone().unwrap_or_default();
        if nonce == "raise:notfound" {
            return Err(LaiError::not_found("thing not found").detail("thing", "x"));
        }
        if nonce == "raise:crash" {
            panic!("internal detail /secret/path");
        }
        if nonce == "events" {
            let delta = |index: i64| ChatDeltaPayload {
                session_id: ctx.session_id,
                index,
                text: format!("part {index}"),
            };
            events
                .emit(ServerEnvelope::response(
                    request.request_id,
                    ServerMessage::ChatDelta(delta(0)),
                ))
                .await;
            // Events with another request id are dropped by `emit` ...
            events
                .emit(ServerEnvelope::response(
                    Uuid::new_v4(),
                    ServerMessage::ChatDelta(delta(99)),
                ))
                .await;
            // ... while `publish` reaches every authenticated connection.
            events
                .publish(ServerEnvelope::response(
                    Uuid::nil(),
                    ServerMessage::ChatDelta(delta(1)),
                ))
                .await;
        }
        if let Some(seconds) = nonce.strip_prefix("sleep:") {
            let seconds: f64 = seconds.parse().unwrap();
            let mut guard = CancelGuard {
                handler: &self.handler,
                finished: false,
            };
            self.handler.started_flag.store(true, Ordering::SeqCst);
            self.handler.started.notify_waiters();
            tokio::time::sleep(Duration::from_secs_f64(seconds)).await;
            guard.finished = true;
        }
        Ok(ServerEnvelope::response(
            request.request_id,
            ServerMessage::Pong(PongPayload {
                nonce: Some(nonce),
                server_time: utc_now(),
            }),
        ))
    }
}

#[derive(Default)]
struct MemoryAudit {
    events: Mutex<Vec<AuditEvent>>,
}

impl MemoryAudit {
    fn of_type(&self, event_type: &str) -> Vec<AuditEvent> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.event_type == event_type)
            .cloned()
            .collect()
    }
}

#[async_trait]
impl AuditSink for MemoryAudit {
    async fn record(&self, event: AuditEvent) -> LaiResult<()> {
        self.events.lock().unwrap().push(event);
        Ok(())
    }
}

// --------------------------------------------------------------------------- harness

struct Harness {
    _dir: TempDir,
    run_dir: PathBuf,
    server: Arc<UnixSocketIpcServer>,
    handler: Arc<SlowPing>,
    audit: Arc<MemoryAudit>,
}

impl Harness {
    fn socket(&self) -> PathBuf {
        self.server.socket_path().to_path_buf()
    }
    fn token(&self) -> String {
        read_token_file(self.server.token_path())
            .unwrap()
            .expose_secret()
            .to_string()
    }
}

fn short_tmp() -> (TempDir, PathBuf) {
    let dir = tempfile::Builder::new()
        .prefix("lai-")
        .tempdir_in("/tmp")
        .unwrap();
    let run_dir = dir.path().join("run");
    std::fs::create_dir(&run_dir).unwrap();
    std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    (dir, run_dir)
}

fn build(
    dir: TempDir,
    run_dir: PathBuf,
    config: IPCConfig,
    verifier: Option<Arc<dyn PeerVerifier>>,
) -> Harness {
    let handler = Arc::new(SlowPing::default());
    let audit = Arc::new(MemoryAudit::default());
    let verifier = verifier.unwrap_or_else(|| Arc::new(KernelPeerVerifier::default()));
    let server = UnixSocketIpcServer::new(
        run_dir.join(&config.socket_name),
        run_dir.join(&config.token_name),
        config,
        Arc::new(FakeDispatcher {
            handler: Arc::clone(&handler),
        }),
        verifier,
        audit.clone(),
        "0.1.0",
    );
    Harness {
        _dir: dir,
        run_dir,
        server: Arc::new(server),
        handler,
        audit,
    }
}

async fn start_with(config: IPCConfig, verifier: Option<Arc<dyn PeerVerifier>>) -> Harness {
    let (dir, run_dir) = short_tmp();
    let harness = build(dir, run_dir, config, verifier);
    harness.server.start().await.unwrap();
    harness
}

async fn start() -> Harness {
    start_with(IPCConfig::default(), None).await
}

fn config(edit: impl FnOnce(&mut IPCConfig)) -> IPCConfig {
    let mut config = IPCConfig::default();
    edit(&mut config);
    config
}

async fn connect(h: &Harness) -> IpcClient {
    IpcClient::connect(
        &h.socket(),
        &read_token_file(h.server.token_path()).unwrap(),
        ConnectOptions {
            client_name: "pytest".into(),
            server_verifier: Some(Arc::new(KernelPeerVerifier::default())),
            ..ConnectOptions::default()
        },
    )
    .await
    .unwrap()
}

fn envelope(type_: &str, payload: Value) -> Value {
    json!({
        "protocol_version": 1,
        "type": type_,
        "request_id": Uuid::new_v4().to_string(),
        "timestamp": utc_now(),
        "payload": payload,
    })
}

fn with(mut message: Value, key: &str, value: Value) -> Value {
    message[key] = value;
    message
}

struct Raw {
    stream: UnixStream,
}

impl Raw {
    async fn connect(path: &Path) -> Raw {
        Raw {
            stream: UnixStream::connect(path).await.unwrap(),
        }
    }

    async fn authed(h: &Harness) -> Raw {
        let mut conn = Raw::connect(&h.socket()).await;
        let reply = conn.hello(&h.token()).await;
        assert_eq!(reply["type"], "auth.ok");
        conn
    }

    async fn send_bytes(&mut self, body: &[u8]) {
        let mut frame = (body.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(body);
        let _ = self.stream.write_all(&frame).await;
    }

    async fn send(&mut self, message: &Value) {
        self.send_bytes(&serde_json::to_vec(message).unwrap()).await;
    }

    async fn recv_timeout(&mut self, timeout: Duration) -> Value {
        tokio::time::timeout(timeout, async {
            let mut header = [0u8; 4];
            self.stream.read_exact(&mut header).await.unwrap();
            let mut body = vec![0u8; u32::from_be_bytes(header) as usize];
            self.stream.read_exact(&mut body).await.unwrap();
            serde_json::from_slice(&body).unwrap()
        })
        .await
        .expect("no reply")
    }

    async fn recv(&mut self) -> Value {
        self.recv_timeout(Duration::from_secs(5)).await
    }

    async fn is_closed(&mut self) -> bool {
        let mut buf = [0u8; 1];
        match tokio::time::timeout(Duration::from_secs(5), self.stream.read(&mut buf)).await {
            Ok(Ok(n)) => n == 0,
            Ok(Err(_)) => true,
            Err(_) => false,
        }
    }

    async fn hello(&mut self, token: &str) -> Value {
        self.send(&envelope(
            "auth.hello",
            json!({"token": token, "client_name": "pytest", "client_version": "0"}),
        ))
        .await;
        self.recv().await
    }
}

fn remote(err: ClientError) -> lai_infra_ipc::RemoteError {
    match err {
        ClientError::Remote(e) => e,
        other => panic!("expected a remote error, got {other:?}"),
    }
}

// --------------------------------------------------------------------------- happy path + files

#[tokio::test]
async fn ping_end_to_end() {
    let h = start().await;
    let client = connect(&h).await;
    assert_eq!(client.auth.protocol_version, 1);
    let pong = client.ping(Some("hello"), None).await.unwrap();
    assert_eq!(pong.nonce.as_deref(), Some("hello"));
    client.close().await;
    assert_eq!(h.audit.of_type("ipc.client_authenticated").len(), 1);
    h.server.stop().await.unwrap();
}

#[tokio::test]
async fn socket_and_token_permissions() {
    let h = start().await;
    let meta = std::fs::symlink_metadata(h.socket()).unwrap();
    assert!(meta.file_type().is_socket());
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    let token_meta = std::fs::metadata(h.server.token_path()).unwrap();
    assert_eq!(token_meta.permissions().mode() & 0o777, 0o600);
    h.server.stop().await.unwrap();
}

// --------------------------------------------------------------------------- authentication

#[tokio::test]
async fn bad_token_rejected_and_audited() {
    let h = start().await;
    let mut conn = Raw::connect(&h.socket()).await;
    let reply = conn.hello(&"x".repeat(43)).await;
    assert_eq!(reply["type"], "error");
    assert_eq!(reply["payload"]["code"], "AUTH_FAILED");
    assert_eq!(reply["payload"]["retryable"], false);
    assert!(conn.is_closed().await);
    let failures = h.audit.of_type("ipc.auth_failed");
    assert!(!failures.is_empty());
    assert_eq!(failures[0].details["reason"], "invalid token");
    h.server.stop().await.unwrap();
}

#[tokio::test]
async fn first_message_must_be_hello() {
    let h = start().await;
    let mut conn = Raw::connect(&h.socket()).await;
    let msg = envelope("system.ping", json!({}));
    conn.send(&msg).await;
    let reply = conn.recv().await;
    assert_eq!(reply["payload"]["code"], "AUTH_REQUIRED");
    assert_eq!(reply["request_id"], msg["request_id"]);
    assert!(conn.is_closed().await);
    h.server.stop().await.unwrap();
}

#[tokio::test]
async fn handshake_timeout() {
    let h = start_with(config(|c| c.handshake_timeout_ms = 100), None).await;
    let mut conn = Raw::connect(&h.socket()).await;
    let reply = conn.recv_timeout(Duration::from_secs(3)).await;
    assert_eq!(reply["payload"]["code"], "AUTH_REQUIRED");
    assert_eq!(reply["request_id"], NIL);
    assert!(conn.is_closed().await);
    h.server.stop().await.unwrap();
}

#[tokio::test]
async fn wrong_peer_uid_rejected() {
    let verifier = Arc::new(KernelPeerVerifier::new(Some(current_euid() + 1)));
    let h = start_with(IPCConfig::default(), Some(verifier)).await;
    let mut conn = Raw::connect(&h.socket()).await;
    let reply = conn.recv().await;
    assert_eq!(reply["payload"]["code"], "PEER_REJECTED");
    assert!(conn.is_closed().await);
    let denied = h.audit.of_type("ipc.peer_rejected");
    assert!(!denied.is_empty());
    assert_eq!(denied[0].details["peer_uid"], json!(current_euid()));
    h.server.stop().await.unwrap();
}

#[tokio::test]
async fn client_verifies_server_uid() {
    let h = start().await;
    let result = IpcClient::connect(
        &h.socket(),
        &read_token_file(h.server.token_path()).unwrap(),
        ConnectOptions {
            server_verifier: Some(Arc::new(KernelPeerVerifier::new(Some(current_euid() + 1)))),
            ..ConnectOptions::default()
        },
    )
    .await;
    let err = result.err().expect("connect must fail");
    assert_eq!(err.code(), Some(ErrorCode::PeerRejected));
    h.server.stop().await.unwrap();
}

#[tokio::test]
async fn second_hello_is_protocol_violation() {
    let h = start().await;
    let mut conn = Raw::authed(&h).await;
    let reply = conn.hello(&h.token()).await;
    assert_eq!(reply["payload"]["code"], "PROTOCOL_VIOLATION");
    h.server.stop().await.unwrap();
}

// --------------------------------------------------------------------------- validation

async fn unsupported_version(during_handshake: bool) {
    let h = start().await;
    let (mut conn, msg) = if during_handshake {
        let conn = Raw::connect(&h.socket()).await;
        let msg = envelope(
            "auth.hello",
            json!({"token": h.token(), "client_name": "x", "client_version": "1"}),
        );
        (conn, with(msg, "protocol_version", json!(2)))
    } else {
        let conn = Raw::authed(&h).await;
        let msg = with(
            envelope("system.ping", json!({})),
            "protocol_version",
            json!(2),
        );
        (conn, msg)
    };
    conn.send(&msg).await;
    let reply = conn.recv().await;
    assert_eq!(reply["type"], "error");
    assert_eq!(reply["payload"]["code"], "UNSUPPORTED_PROTOCOL_VERSION");
    assert_eq!(reply["request_id"], msg["request_id"]);
    if during_handshake {
        assert!(conn.is_closed().await);
    }
    h.server.stop().await.unwrap();
}

#[tokio::test]
async fn unsupported_version_during_handshake() {
    unsupported_version(true).await;
}

#[tokio::test]
async fn unsupported_version_after_handshake() {
    unsupported_version(false).await;
}

#[tokio::test]
async fn validation_errors_keep_connection_usable() {
    let h = start().await;
    let mut conn = Raw::authed(&h).await;
    let cases = [
        (
            with(envelope("system.ping", json!({})), "extra_field", json!(1)),
            "VALIDATION_FAILED",
        ),
        (
            envelope("system.ping", json!({"nonce": "x", "admin": true})),
            "VALIDATION_FAILED",
        ),
        (
            envelope("system.teleport", json!({})),
            "UNKNOWN_MESSAGE_TYPE",
        ),
        (
            with(envelope("system.ping", json!({})), "timeout_ms", json!(0)),
            "VALIDATION_FAILED",
        ),
    ];
    for (message, code) in cases {
        conn.send(&message).await;
        let reply = conn.recv().await;
        assert_eq!(reply["payload"]["code"], code, "{message} -> {reply}");
        assert_eq!(reply["request_id"], message["request_id"]);
    }
    conn.send_bytes(b"{definitely not json").await;
    let reply = conn.recv().await;
    assert_eq!(reply["payload"]["code"], "BAD_FRAME");
    let ok = envelope("system.ping", json!({"nonce": "still-alive"}));
    conn.send(&ok).await;
    let reply = conn.recv().await;
    assert_eq!(reply["type"], "system.pong");
    assert_eq!(reply["payload"]["nonce"], "still-alive");
    h.server.stop().await.unwrap();
}

#[tokio::test]
async fn oversized_frame_closes_connection() {
    let h = start_with(config(|c| c.max_frame_bytes = 4096), None).await;
    let mut conn = Raw::authed(&h).await;
    conn.send_bytes(&[b'x'; 5000]).await;
    let reply = conn.recv().await;
    assert_eq!(reply["payload"]["code"], "FRAME_TOO_LARGE");
    assert_eq!(reply["payload"]["details"]["max_frame_bytes"], 4096);
    assert!(conn.is_closed().await);
    h.server.stop().await.unwrap();
}

#[tokio::test]
async fn oversized_hello_frame() {
    let h = start_with(config(|c| c.max_frame_bytes = 4096), None).await;
    let mut conn = Raw::connect(&h.socket()).await;
    let mut body = vec![b'{'];
    body.extend(std::iter::repeat_n(b' ', 9000));
    body.push(b'}');
    conn.send_bytes(&body).await;
    let reply = conn.recv().await;
    assert_eq!(reply["payload"]["code"], "FRAME_TOO_LARGE");
    assert!(conn.is_closed().await);
    h.server.stop().await.unwrap();
}

// --------------------------------------------------------------------------- timeouts / errors

#[tokio::test]
async fn request_timeout() {
    let h = start().await;
    let client = connect(&h).await;
    let err = remote(client.ping(Some("sleep:5"), Some(100)).await.unwrap_err());
    assert_eq!(err.code(), ErrorCode::Timeout);
    assert!(err.remote_retryable());
    assert_eq!(
        err.payload.details,
        *json!({"timeout_ms": 100}).as_object().unwrap()
    );
    assert!(
        h.handler.is_cancelled(),
        "handler task must be cancelled at the deadline"
    );
    let pong = client.ping(Some("fast"), None).await.unwrap();
    assert_eq!(pong.nonce.as_deref(), Some("fast"));
    client.close().await;
    h.server.stop().await.unwrap();
}

#[tokio::test]
async fn default_timeout_applies() {
    let h = start_with(config(|c| c.default_timeout_ms = 150), None).await;
    let client = connect(&h).await;
    let err = remote(client.ping(Some("sleep:5"), None).await.unwrap_err());
    assert_eq!(err.code(), ErrorCode::Timeout);
    client.close().await;
    h.server.stop().await.unwrap();
}

#[tokio::test]
async fn timeout_above_server_max_rejected() {
    let h = start_with(
        config(|c| {
            c.max_timeout_ms = 1000;
            c.default_timeout_ms = 500;
        }),
        None,
    )
    .await;
    let client = connect(&h).await;
    let err = remote(client.ping(None, Some(5000)).await.unwrap_err());
    assert_eq!(err.code(), ErrorCode::ValidationFailed);
    client.close().await;
    h.server.stop().await.unwrap();
}

#[tokio::test]
async fn handler_errors_are_structured() {
    let h = start().await;
    let client = connect(&h).await;
    let err = remote(client.ping(Some("raise:notfound"), None).await.unwrap_err());
    assert_eq!(err.code(), ErrorCode::NotFound);
    assert_eq!(
        err.payload.details,
        *json!({"thing": "x"}).as_object().unwrap()
    );
    let crash = remote(client.ping(Some("raise:crash"), None).await.unwrap_err());
    assert_eq!(crash.code(), ErrorCode::InternalError);
    assert!(!crash.message().contains("secret"));
    // The connection survives a crashed handler.
    assert!(client.ping(Some("after"), None).await.is_ok());
    client.close().await;
    h.server.stop().await.unwrap();
}

// --------------------------------------------------------------------------- cancellation

#[tokio::test]
async fn cancel_in_flight_request() {
    let h = start().await;
    let client = Arc::new(connect(&h).await);
    let slow = IpcClient::build_ping(Some("sleep:10".into()), Some(20_000));
    let pending = {
        let client = Arc::clone(&client);
        let slow = slow.clone();
        tokio::spawn(async move { client.request(&slow, None, None).await })
    };
    h.handler.wait_started().await;
    let ack = client.cancel(slow.request_id).await.unwrap();
    assert!(ack.cancelled);
    assert_eq!(ack.target_request_id, slow.request_id);
    let result = tokio::time::timeout(Duration::from_secs(5), pending)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(result.request_id, slow.request_id);
    match result.message {
        ServerMessage::Error(payload) => assert_eq!(payload.code, ErrorCode::Cancelled),
        other => panic!("expected error, got {other:?}"),
    }
    assert!(h.handler.is_cancelled());
    let pong = client.ping(Some("after"), None).await.unwrap();
    assert_eq!(pong.nonce.as_deref(), Some("after"));
    client.close().await;
    h.server.stop().await.unwrap();
}

#[tokio::test]
async fn cancel_unknown_request() {
    let h = start().await;
    let client = connect(&h).await;
    let ack = client.cancel(Uuid::new_v4()).await.unwrap();
    assert!(!ack.cancelled);
    client.close().await;
    h.server.stop().await.unwrap();
}

#[tokio::test]
async fn disconnect_cancels_in_flight() {
    let h = start().await;
    let client = Arc::new(connect(&h).await);
    {
        let client = Arc::clone(&client);
        tokio::spawn(async move {
            let request = IpcClient::build_ping(Some("sleep:10".into()), None);
            let _ = client.request(&request, None, None).await;
        });
    }
    h.handler.wait_started().await;
    client.close().await;
    h.handler.wait_cancelled().await;
    h.server.stop().await.unwrap();
}

#[tokio::test]
async fn duplicate_request_id() {
    let h = start().await;
    let mut conn = Raw::authed(&h).await;
    let msg = envelope("system.ping", json!({"nonce": "sleep:1"}));
    conn.send(&msg).await;
    h.handler.wait_started().await;
    conn.send(&msg).await;
    let reply = conn.recv().await;
    assert_eq!(reply["payload"]["code"], "DUPLICATE_REQUEST_ID");
    let last = conn.recv().await;
    assert_eq!(last["type"], "system.pong");
    assert_eq!(last["request_id"], msg["request_id"]);
    h.server.stop().await.unwrap();
}

#[tokio::test]
async fn max_inflight_per_connection() {
    let h = start_with(config(|c| c.max_inflight_per_connection = 2), None).await;
    let mut conn = Raw::authed(&h).await;
    for _ in 0..2 {
        conn.send(&envelope("system.ping", json!({"nonce": "sleep:0.5"})))
            .await;
    }
    let extra = envelope("system.ping", json!({}));
    conn.send(&extra).await;
    let reply = conn.recv().await;
    assert_eq!(reply["request_id"], extra["request_id"]);
    assert_eq!(reply["payload"]["code"], "RESOURCE_EXHAUSTED");
    assert_eq!(reply["payload"]["retryable"], true);
    h.server.stop().await.unwrap();
}

#[tokio::test]
async fn max_connections() {
    let h = start_with(config(|c| c.max_connections = 1), None).await;
    let _first = Raw::authed(&h).await;
    let mut second = Raw::connect(&h.socket()).await;
    let reply = second.recv().await;
    assert_eq!(reply["payload"]["code"], "RESOURCE_EXHAUSTED");
    assert!(second.is_closed().await);
    h.server.stop().await.unwrap();
}

// --------------------------------------------------------------------------- events

#[tokio::test]
async fn events_reach_the_request_and_broadcasts_reach_everyone() {
    let h = start().await;
    let client = connect(&h).await;
    let other = connect(&h).await;
    let seen: Arc<Mutex<Vec<ServerEnvelope>>> = Arc::default();
    let sink = Arc::clone(&seen);
    let request = IpcClient::build_ping(Some("events".into()), None);
    let reply = client
        .request(
            &request,
            Some(Duration::from_secs(5)),
            Some(Arc::new(move |event| sink.lock().unwrap().push(event))),
        )
        .await
        .unwrap();
    assert_eq!(reply.message_type(), "system.pong");
    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen.len(),
        1,
        "only the request's own event is delivered to it"
    );
    match &seen[0].message {
        ServerMessage::ChatDelta(delta) => assert_eq!(delta.index, 0),
        other => panic!("unexpected event {other:?}"),
    }
    for c in [&client, &other] {
        let event = tokio::time::timeout(Duration::from_secs(5), c.next_unsolicited())
            .await
            .unwrap()
            .unwrap();
        match event.message {
            ServerMessage::ChatDelta(delta) => assert_eq!(delta.index, 1),
            other => panic!("unexpected event {other:?}"),
        }
    }
    client.close().await;
    other.close().await;
    h.server.stop().await.unwrap();
}

// --------------------------------------------------------------------------- shutdown / lifecycle

#[tokio::test]
async fn graceful_drain_completes_inflight() {
    let h = start_with(config(|c| c.drain_timeout_ms = 5000), None).await;
    let mut conn = Raw::authed(&h).await;
    let slow = envelope("system.ping", json!({"nonce": "sleep:0.5"}));
    conn.send(&slow).await;
    h.handler.wait_started().await;
    let stopper = {
        let server = Arc::clone(&h.server);
        tokio::spawn(async move { server.stop().await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    let late = envelope("system.ping", json!({"nonce": "late"}));
    conn.send(&late).await;
    let replies = [conn.recv().await, conn.recv().await];
    let by_id = |id: &Value| replies.iter().find(|r| &r["request_id"] == id).unwrap();
    assert_eq!(
        by_id(&late["request_id"])["payload"]["code"],
        "SHUTTING_DOWN"
    );
    assert_eq!(by_id(&slow["request_id"])["type"], "system.pong");
    tokio::time::timeout(Duration::from_secs(10), stopper)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(conn.is_closed().await);
    assert!(!h.socket().exists());
    assert!(!h.server.token_path().exists());
}

#[tokio::test]
async fn drain_timeout_aborts_inflight() {
    let h = start_with(config(|c| c.drain_timeout_ms = 200), None).await;
    let mut conn = Raw::authed(&h).await;
    let slow = envelope("system.ping", json!({"nonce": "sleep:30"}));
    conn.send(&slow).await;
    h.handler.wait_started().await;
    tokio::time::timeout(Duration::from_secs(10), h.server.stop())
        .await
        .unwrap()
        .unwrap();
    let reply = conn.recv().await;
    assert_eq!(reply["request_id"], slow["request_id"]);
    assert_eq!(reply["payload"]["code"], "SHUTTING_DOWN");
    assert!(h.handler.is_cancelled());
}

#[tokio::test]
async fn stale_socket_replaced() {
    let (dir, run_dir) = short_tmp();
    let config = IPCConfig::default();
    drop(std::os::unix::net::UnixListener::bind(run_dir.join(&config.socket_name)).unwrap());
    let h = build(dir, run_dir, config, None);
    h.server.start().await.unwrap();
    let client = connect(&h).await;
    client.ping(None, None).await.unwrap();
    client.close().await;
    h.server.stop().await.unwrap();
}

#[tokio::test]
async fn non_socket_at_socket_path_refused() {
    let (dir, run_dir) = short_tmp();
    let config = IPCConfig::default();
    let socket_path = run_dir.join(&config.socket_name);
    std::fs::write(&socket_path, "not a socket").unwrap();
    let h = build(dir, run_dir, config, None);
    let err = h.server.start().await.unwrap_err();
    assert!(err.is(ErrorKind::SecurityPolicy), "{err:?}");
    assert_eq!(
        std::fs::read_to_string(&socket_path).unwrap(),
        "not a socket"
    );
    assert!(!h.server.token_path().exists());
    assert!(h.run_dir.exists());
}

#[tokio::test]
async fn run_dir_open_to_others_refused() {
    let (dir, run_dir) = short_tmp();
    std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let h = build(dir, run_dir, IPCConfig::default(), None);
    let err = h.server.start().await.unwrap_err();
    assert!(err.is(ErrorKind::SecurityPolicy), "{err:?}");
}

#[tokio::test]
async fn health_reflects_serving_state() {
    let h = start().await;
    assert!(h.server.is_serving());
    assert!(h.server.check_health().await.healthy);
    h.server.stop().await.unwrap();
    assert!(!h.server.is_serving());
    assert!(!h.server.check_health().await.healthy);
}
